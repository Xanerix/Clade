//! OpenAI 官方 Sign in with ChatGPT (SIWC) 开源客户端认证、JWKS 验签、令牌刷新、撤销与模型拉取。
//! 遵循 https://developers.openai.com/siwc/token-sharing-open-source 规范：
//! - 动态注册独立 client_id（`client_id=dynamic_agent_client` + `agent_name_hint` + 持久化 `ext_agent_host_id`）
//! - 仅使用 `127.0.0.1` loopback `/auth/callback`（不替换为 `localhost`）
//! - 通过 `https://auth.openai.com/.well-known/jwks.json` 校验 `id_token` RS256 签名与 OIDC 声明
//! - 使用公有 `https://api.openai.com/v1/models` 与 `https://api.openai.com/v1/responses`
//! 不依赖 tauri，GUI 与 clade 网关共用。

use crate::core::{AuthStatus, Global};
use crate::oauth::{
    self, base64url_decode, base64url_encode, build_http_client, query_escape, truncate, CancelSlot,
    OAUTH_HTTP_TIMEOUT, TOKEN_REFRESH_BUFFER_MS,
};
use anyhow::{bail, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{RsaPublicKeyComponents, RSA_PKCS1_2048_8192_SHA256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::time::Duration;

pub const ISSUER: &str = "https://auth.openai.com";
pub const AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const REVOCATION_URL: &str = "https://auth.openai.com/api/accounts/oauth/revoke";
pub const JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";

pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const MODELS_URL: &str = "https://api.openai.com/v1/models";
pub const RESPONSES_URL: &str = "https://api.openai.com/v1/responses";
pub const USAGE_SETTINGS_URL: &str = "https://chatgpt.com/settings/usage";

pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const AGENT_NAME_HINT: &str = "Clade";
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const PLAN_USAGE_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const REQUESTED_SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";

const HOST_ID_KEYRING_USER: &str = "siwc:host_id";
const CLOCK_SKEW_SECS: i64 = 60;

/// 持久化的 OpenAI SIWC 凭据（存在 Windows 凭据管理器 `oauth:<card_id>`）。
/// 退出登录后保留 `client_id` / `ext_agent_host_id` / `subject` / `email` 以便再次登录复用已注册客户端；
/// 删卡时完整清除。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenAiSiwcCreds {
    /// 动态注册签发的独立 client_id（如 `oaiapp_...`），绝不存 `dynamic_agent_client`
    pub client_id: String,
    /// 本机稳定的 host 标识（`urn:uuid:...`）
    pub ext_agent_host_id: String,
    /// 经 JWKS 验签后的 OIDC `sub`
    pub subject: String,
    pub email: String,
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    pub scopes: Vec<String>,
    /// access_token 过期时间戳（毫秒）
    pub expires_at_ms: i64,
    /// OpenAI 建议的最早刷新时间戳（毫秒，0 表示未提供）
    pub earliest_refresh_at_ms: i64,
    pub updated_at_ms: i64,
}

impl OpenAiSiwcCreds {
    pub fn is_logged_in(&self) -> bool {
        !self.access_token.is_empty() || !self.refresh_token.is_empty()
    }

    pub fn has_saved_client(&self) -> bool {
        !self.client_id.is_empty() && self.client_id != DYNAMIC_CLIENT_ID
    }

    pub fn has_plan_usage(&self) -> bool {
        self.scopes.iter().any(|s| s == PLAN_USAGE_SCOPE)
    }

    pub fn is_expiring_soon(&self) -> bool {
        let now = chrono::Utc::now().timestamp_millis();
        self.expires_at_ms - now < TOKEN_REFRESH_BUFFER_MS
    }

    pub fn to_auth_status(&self) -> AuthStatus {
        let logged_in = self.is_logged_in();
        let plan_usage_enabled = if logged_in { Some(self.has_plan_usage()) } else { None };
        let saved_client = if !logged_in && self.has_saved_client() { Some(true) } else { None };
        let subscription_type = if !logged_in {
            String::new()
        } else if self.has_plan_usage() {
            "ChatGPT 套餐".into()
        } else {
            "未授权套餐用量".into()
        };
        AuthStatus {
            logged_in,
            email: self.email.clone(),
            org_name: self.client_id.clone(),
            subscription_type,
            bridge_ready: None,
            plan_usage_enabled,
            saved_client,
        }
    }
}

#[derive(Debug, Deserialize)]
struct SiwcTokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    id_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    earliest_refresh_at: Option<Value>,
    #[serde(default)]
    scope: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwksDocument {
    keys: Vec<JwkKey>,
}

#[derive(Debug, Deserialize)]
struct JwkKey {
    kty: String,
    #[serde(default)]
    kid: Option<String>,
    #[serde(rename = "use", default)]
    key_use: Option<String>,
    #[serde(default)]
    alg: Option<String>,
    #[serde(default)]
    n: Option<String>,
    #[serde(default)]
    e: Option<String>,
}

#[derive(Debug, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    kid: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedIdClaims {
    pub subject: String,
    pub email: String,
}

#[derive(Debug, Clone)]
pub struct AuthorizeOptions<'a> {
    pub client_id: &'a str,
    pub is_new_registration: bool,
    pub ext_agent_host_id: &'a str,
    pub redirect_uri: &'a str,
    pub state: &'a str,
    pub nonce: &'a str,
    pub code_verifier: &'a str,
    pub login_hint: Option<&'a str>,
    pub force_consent: bool,
}

// ---------- Host ID 与凭据读写 ----------

/// 读取或首次生成本机稳定的 `ext_agent_host_id`（`urn:uuid:<uuidv4>`），存 Windows 凭据管理器。
pub fn get_or_create_host_id() -> Result<String> {
    static CACHED: OnceLock<String> = OnceLock::new();
    if let Some(id) = CACHED.get() {
        return Ok(id.clone());
    }
    let entry = keyring::Entry::new("clade", HOST_ID_KEYRING_USER)?;
    let id = match entry.get_password() {
        Ok(existing) if existing.trim().starts_with("urn:uuid:") || existing.trim().starts_with("urn:ietf:params:oauth:jwk-thumbprint:") => {
            existing.trim().to_string()
        }
        _ => {
            let fresh = format!("urn:uuid:{}", uuid::Uuid::new_v4());
            entry.set_password(&fresh).context("保存 SIWC host_id 到 Windows 凭据管理器失败")?;
            fresh
        }
    };
    let _ = CACHED.set(id.clone());
    Ok(id)
}

pub fn load_creds(card_id: &str) -> Result<Option<OpenAiSiwcCreds>> {
    oauth::load_creds_json(card_id)
}

pub fn save_creds(card_id: &str, creds: &OpenAiSiwcCreds) -> Result<()> {
    oauth::save_creds_json(card_id, creds)
}

pub fn auth_status(card_id: &str) -> Result<AuthStatus> {
    match load_creds(card_id)? {
        Some(c) => Ok(c.to_auth_status()),
        None => Ok(AuthStatus::default()),
    }
}

/// 退出登录：尝试调用官方 `revocation_endpoint` 撤销 `refresh_token`，清理本地令牌但保留已签发的 `client_id` 与账号映射。
/// 若远端撤销未能确认，仍会清理本地令牌并返回提示错误，告知用户可在 ChatGPT 设置中断开连接。
pub fn logout(card_id: &str, global: &Global) -> Result<()> {
    let Some(mut creds) = load_creds(card_id)? else {
        return Ok(());
    };
    let revoke_err = if !creds.refresh_token.is_empty() && creds.has_saved_client() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        rt.block_on(revoke_refresh_token(global, &creds.client_id, &creds.refresh_token)).err()
    } else {
        None
    };

    // 按规范：退出登录清空 access/refresh/id_token 与 scopes，保留 client_id / host_id / subject / email 供后续续签。
    creds.access_token.clear();
    creds.refresh_token.clear();
    creds.id_token.clear();
    creds.scopes.clear();
    creds.expires_at_ms = 0;
    creds.updated_at_ms = chrono::Utc::now().timestamp_millis();

    if creds.has_saved_client() {
        save_creds(card_id, &creds)?;
    } else {
        oauth::delete_creds(card_id)?;
    }

    if let Some(e) = revoke_err {
        bail!("本地登录令牌已清除，但远端撤销未确认（{e:#}）。如需彻底断开，请在 ChatGPT 设置中移除该应用。");
    }
    Ok(())
}

/// 删卡时调用：尽力撤销远端 refresh_token，随后彻底清除凭据管理器条目。
pub fn delete_card_creds(card_id: &str, global: &Global) -> Result<()> {
    if let Ok(Some(creds)) = load_creds(card_id)
        && !creds.refresh_token.is_empty()
        && creds.has_saved_client()
        && let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build()
    {
        let _ = rt.block_on(revoke_refresh_token(global, &creds.client_id, &creds.refresh_token));
    }
    oauth::delete_creds(card_id)
}

async fn revoke_refresh_token(global: &Global, client_id: &str, refresh_token: &str) -> Result<()> {
    let client = build_http_client(global, Duration::from_secs(15))?;
    let mut last_err = None;
    for attempt in 0..2 {
        let resp = client
            .post(REVOCATION_URL)
            .form(&[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", client_id),
            ])
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => return Ok(()),
            Ok(r) if r.status().is_server_error() && attempt == 0 => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                last_err = Some(anyhow::anyhow!("HTTP {status}：{}", truncate(&text, 200)));
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            Ok(r) => {
                let status = r.status();
                let text = r.text().await.unwrap_or_default();
                bail!("撤销接口返回 HTTP {status}：{}", truncate(&text, 200));
            }
            Err(e) => {
                last_err = Some(anyhow::Error::new(e));
                if attempt == 0 {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("撤销请求失败")))
}

// ---------- 浏览器 PKCE + OIDC 登录 ----------

static BROWSER_CANCEL: CancelSlot = CancelSlot::new();

pub fn cancel_browser_login() {
    BROWSER_CANCEL.cancel();
}

fn generate_random_b64url_32() -> Result<String> {
    let rng = SystemRandom::new();
    let mut buf = [0u8; 32];
    rng.fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("生成安全随机字节失败"))?;
    Ok(base64url_encode(&buf))
}

pub fn build_authorize_url(opts: &AuthorizeOptions<'_>) -> String {
    let challenge = base64url_encode(&Sha256::digest(opts.code_verifier.as_bytes()));
    let mut params: Vec<(&str, &str)> = vec![
        ("client_id", opts.client_id),
        ("response_type", "code"),
        ("redirect_uri", opts.redirect_uri),
        ("scope", REQUESTED_SCOPES),
        ("resource", RESOURCE),
        ("state", opts.state),
        ("nonce", opts.nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", challenge.as_str()),
        ("ext_agent_host_id", opts.ext_agent_host_id),
    ];
    if opts.is_new_registration {
        params.push(("agent_name_hint", AGENT_NAME_HINT));
    } else {
        // 对齐官方 @siwc/local 安全规范：不把已保存的 id_token 放进浏览器进程参数，仅传 login_hint。
        if let Some(login) = opts.login_hint.filter(|s| !s.is_empty()) {
            params.push(("login_hint", login));
        }
        if opts.force_consent {
            params.push(("prompt", "consent"));
        }
    }
    let query = params
        .iter()
        .map(|(k, v)| format!("{}={}", query_escape(k), query_escape(v)))
        .collect::<Vec<_>>()
        .join("&");
    format!("{AUTHORIZE_URL}?{query}")
}

/// 校验回调参数并确定本次换码要使用的已签发 `client_id`。
pub fn resolve_callback_client_id(
    params: &HashMap<String, String>,
    is_new_registration: bool,
    expected_client_id: Option<&str>,
) -> Result<(String, String)> {
    if let Some(iss) = params.get("iss").map(String::as_str).filter(|s| !s.is_empty())
        && iss != ISSUER
    {
        bail!("登录回调的 issuer（{iss}）与预期不符");
    }
    let code = params
        .get("code")
        .filter(|s| !s.is_empty())
        .context("登录回调缺少授权码")?
        .clone();
    let returned_cid = params
        .get("client_id")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    let issued_client_id = if is_new_registration {
        match returned_cid {
            Some(cid) if cid != DYNAMIC_CLIENT_ID => cid.to_string(),
            Some(_) => bail!("动态注册回调返回了占位 client_id，请重试"),
            None => bail!("动态注册未返回签发的 client_id，注册未完成"),
        }
    } else {
        let saved = expected_client_id
            .filter(|s| !s.is_empty() && *s != DYNAMIC_CLIENT_ID)
            .context("缺少已保存的 SIWC client_id")?;
        if let Some(cid) = returned_cid
            && cid != saved
        {
            bail!("回调返回的 client_id 与当前卡已绑定客户端不一致，已拒绝替换");
        }
        saved.to_string()
    };

    Ok((code, issued_client_id))
}

/// 启动本地 `127.0.0.1` 随机端口回调服务，打开浏览器完成官方 Sign in with ChatGPT 登录。
/// - `fresh = true`：强制按 `dynamic_agent_client` 注册新客户端（用于切换不同 ChatGPT 账号或工作区）。
/// - `force_consent = true`：附带 `prompt=consent`（用于用户先前拒绝 `chatgpt.tokens.use.direct` 后重新授权套餐权限）。
/// 遵循官方 `@siwc/local` 约定：收到动态注册回调后立即持久化签发的 `client_id`；若首次换码返回 `invalid_grant`，
/// 使用已签发 `client_id` 自动重新发起一次授权（不再重复注册新应用）。
pub async fn browser_login(
    card_id: &str,
    global: &Global,
    fresh: bool,
    force_consent: bool,
) -> Result<AuthStatus> {
    cancel_browser_login();

    let mut previous = if fresh { None } else { load_creds(card_id)? };
    let host_id = previous
        .as_ref()
        .filter(|c| c.has_saved_client() && !c.ext_agent_host_id.is_empty())
        .map(|c| c.ext_agent_host_id.clone())
        .map(Ok)
        .unwrap_or_else(get_or_create_host_id)?;

    let client = build_http_client(global, OAUTH_HTTP_TIMEOUT)?;

    for attempt in 0..2 {
        let saved_prev = previous.as_ref().filter(|c| c.has_saved_client());
        let is_new_registration = saved_prev.is_none();

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("监听本机 127.0.0.1 随机回调端口失败")?;
        let port = listener.local_addr()?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}{CALLBACK_PATH}");

        let verifier = generate_random_b64url_32()?;
        let state = generate_random_b64url_32()?;
        let nonce = generate_random_b64url_32()?;

        let req_client_id = saved_prev.map(|c| c.client_id.as_str()).unwrap_or(DYNAMIC_CLIENT_ID);
        let url = build_authorize_url(&AuthorizeOptions {
            client_id: req_client_id,
            is_new_registration,
            ext_agent_host_id: &host_id,
            redirect_uri: &redirect_uri,
            state: &state,
            nonce: &nonce,
            code_verifier: &verifier,
            login_hint: saved_prev.map(|c| c.email.as_str()),
            force_consent,
        });

        let cb_params =
            oauth::wait_browser_callback_params(listener, CALLBACK_PATH, &url, state, &BROWSER_CANCEL).await?;
        let (code, issued_client_id) =
            resolve_callback_client_id(&cb_params, is_new_registration, saved_prev.map(|c| c.client_id.as_str()))?;

        // 换码前先落盘已签发的 client_id，防止一次性 code 失败/过期后丢失注册导致重复创建应用。
        if is_new_registration {
            let pending = OpenAiSiwcCreds {
                client_id: issued_client_id.clone(),
                ext_agent_host_id: host_id.clone(),
                updated_at_ms: chrono::Utc::now().timestamp_millis(),
                ..Default::default()
            };
            let _ = save_creds(card_id, &pending);
        }

        let tokens = match exchange_code_for_tokens_inner(
            &client,
            TOKEN_URL,
            &issued_client_id,
            &code,
            &verifier,
            &redirect_uri,
        )
        .await
        {
            Ok(t) => t,
            Err(TokenExchangeError::InvalidGrant(detail)) if attempt == 0 && is_new_registration => {
                // 官方文档与 @siwc/local：换码遇 invalid_grant 时丢弃旧码，用已签发的 client_id 重发起一次授权
                previous = Some(OpenAiSiwcCreds {
                    client_id: issued_client_id,
                    ext_agent_host_id: host_id.clone(),
                    ..Default::default()
                });
                let _ = detail;
                continue;
            }
            Err(TokenExchangeError::InvalidGrant(detail)) | Err(TokenExchangeError::Other(detail)) => {
                let mut keys: Vec<&str> = cb_params.keys().map(String::as_str).collect();
                keys.sort_unstable();
                bail!(
                    "{detail} [attempt={}, mode={}, client_id={}, code_len={}, redirect_uri={}, cb_keys={}]",
                    attempt + 1,
                    if is_new_registration { "new_reg" } else { "reauth" },
                    issued_client_id,
                    code.len(),
                    redirect_uri,
                    keys.join(",")
                );
            }
        };

        let id_token = tokens
            .id_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("SIWC 令牌响应缺少 id_token")?;

        let jwks = fetch_jwks(&client).await?;
        let now_secs = chrono::Utc::now().timestamp();
        let verified = verify_id_token(id_token, &jwks, &issued_client_id, &nonce, now_secs)?;

        // 续签已保存账号时，确认返回身份与原账号一致再替换凭据
        if let Some(prev) = saved_prev
            && !prev.subject.is_empty()
            && verified.subject != prev.subject
        {
            bail!("重新登录的 ChatGPT 账号与当前卡已绑定账号不一致。如需换号，请点击「切换账号」重新注册。");
        }

        let scopes = extract_granted_scopes(tokens.scope.as_deref(), &tokens.access_token);
        let now_ms = chrono::Utc::now().timestamp_millis();
        let expires_at_ms = compute_expires_at_ms(tokens.expires_in, &tokens.access_token, now_ms);
        let earliest_refresh_at_ms = parse_earliest_refresh_at_ms(tokens.earliest_refresh_at.as_ref());

        let creds = OpenAiSiwcCreds {
            client_id: issued_client_id,
            ext_agent_host_id: host_id,
            subject: verified.subject,
            email: if !verified.email.is_empty() {
                verified.email
            } else {
                saved_prev.map(|p| p.email.clone()).unwrap_or_default()
            },
            id_token: id_token.to_string(),
            access_token: tokens.access_token,
            refresh_token: tokens
                .refresh_token
                .filter(|s| !s.trim().is_empty())
                .or_else(|| saved_prev.map(|p| p.refresh_token.clone()).filter(|s| !s.is_empty()))
                .unwrap_or_default(),
            scopes,
            expires_at_ms,
            earliest_refresh_at_ms,
            updated_at_ms: now_ms,
        };

        save_creds(card_id, &creds)?;
        return Ok(creds.to_auth_status());
    }

    bail!("SIWC 登录未能完成，请重试")
}

// ---------- Token 交换、JWKS 验签与刷新 ----------

enum TokenExchangeError {
    InvalidGrant(String),
    Other(String),
}

async fn exchange_code_for_tokens_inner(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    code: &str,
    code_verifier: &str,
    redirect_uri: &str,
) -> std::result::Result<SiwcTokenResponse, TokenExchangeError> {
    let resp = client
        .post(token_url)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("code_verifier", code_verifier),
            ("redirect_uri", redirect_uri),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .map_err(|e| TokenExchangeError::Other(format!("换取 SIWC OAuth Token 失败：{e}")))?;

    let status = resp.status();
    let req_id = resp
        .headers()
        .get("x-request-id")
        .and_then(|h| h.to_str().ok())
        .map(|id| format!(" (req_id={id})"))
        .unwrap_or_default();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let msg = format!("换取 SIWC Token 失败（HTTP {status}）{req_id}：{}", truncate(&text, 300));
        if parse_oauth_error_code(&text).as_deref() == Some("invalid_grant") {
            return Err(TokenExchangeError::InvalidGrant(msg));
        }
        return Err(TokenExchangeError::Other(msg));
    }

    resp.json()
        .await
        .map_err(|e| TokenExchangeError::Other(format!("解析 SIWC Token 响应失败：{e}")))
}

async fn fetch_jwks(client: &reqwest::Client) -> Result<JwksDocument> {
    let resp = client
        .get(JWKS_URL)
        .send()
        .await
        .context("拉取 OpenAI JWKS 公钥集失败")?;
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        bail!("拉取 OpenAI JWKS 失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    resp.json().await.context("解析 OpenAI JWKS JSON 失败")
}

/// 使用 JWKS 验证 OIDC `id_token` 的 RS256 签名及 `iss`、`aud`/`azp`、`exp`、`nbf`、`nonce`、`sub`。
fn verify_id_token(
    id_token: &str,
    jwks: &JwksDocument,
    expected_client_id: &str,
    expected_nonce: &str,
    now_secs: i64,
) -> Result<VerifiedIdClaims> {
    verify_id_token_with_keys(id_token, &jwks.keys, expected_client_id, expected_nonce, now_secs)
}

/// 供单测与外部调用的纯文本 JWKS 验签入口。
pub fn verify_id_token_with_jwks_str(
    id_token: &str,
    jwks_json: &str,
    expected_client_id: &str,
    expected_nonce: &str,
    now_secs: i64,
) -> Result<VerifiedIdClaims> {
    let doc: JwksDocument = serde_json::from_str(jwks_json).context("解析 JWKS 失败")?;
    verify_id_token_with_keys(id_token, &doc.keys, expected_client_id, expected_nonce, now_secs)
}

fn verify_id_token_with_keys(
    id_token: &str,
    keys: &[JwkKey],
    expected_client_id: &str,
    expected_nonce: &str,
    now_secs: i64,
) -> Result<VerifiedIdClaims> {
    let mut parts = id_token.split('.');
    let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        bail!("id_token 格式无效（不是标准三段 JWT）");
    };

    let header_bytes = base64url_decode(header_b64).context("id_token header base64url 解码失败")?;
    let header: JwtHeader = serde_json::from_slice(&header_bytes).context("解析 id_token header 失败")?;
    if header.alg != "RS256" {
        bail!("不支持的 id_token 签名算法：{}", header.alg);
    }

    let sig_bytes = base64url_decode(sig_b64).context("id_token 签名 base64url 解码失败")?;
    let signing_input = format!("{header_b64}.{payload_b64}");

    let candidates: Vec<&JwkKey> = keys
        .iter()
        .filter(|k| {
            k.kty == "RSA"
                && k.key_use.as_deref().is_none_or(|u| u == "sig")
                && k.alg.as_deref().is_none_or(|a| a == "RS256")
                && match (&header.kid, &k.kid) {
                    (Some(want), Some(have)) => want == have,
                    (Some(_), None) => false,
                    (None, _) => true,
                }
        })
        .collect();

    if candidates.is_empty() {
        bail!("OpenAI JWKS 中未找到匹配 kid={:?} 的 RS256 公钥", header.kid);
    }

    let mut verified_sig = false;
    for key in candidates {
        let (Some(n_b64), Some(e_b64)) = (key.n.as_deref(), key.e.as_deref()) else {
            continue;
        };
        let (Some(n), Some(e)) = (base64url_decode(n_b64), base64url_decode(e_b64)) else {
            continue;
        };
        let pub_key = RsaPublicKeyComponents { n: &n, e: &e };
        if pub_key
            .verify(&RSA_PKCS1_2048_8192_SHA256, signing_input.as_bytes(), &sig_bytes)
            .is_ok()
        {
            verified_sig = true;
            break;
        }
    }
    if !verified_sig {
        bail!("id_token RS256 签名校验失败");
    }

    let payload_bytes = base64url_decode(payload_b64).context("id_token payload base64url 解码失败")?;
    let payload: Value = serde_json::from_slice(&payload_bytes).context("解析 id_token payload 失败")?;

    let iss = payload.get("iss").and_then(Value::as_str).unwrap_or_default();
    if iss != ISSUER {
        bail!("id_token issuer 不匹配：{iss}");
    }

    let aud_ok = match payload.get("aud") {
        Some(Value::String(s)) => s == expected_client_id,
        Some(Value::Array(arr)) => {
            let contains = arr.iter().any(|v| v.as_str() == Some(expected_client_id));
            if !contains {
                false
            } else if arr.len() > 1 {
                payload.get("azp").and_then(Value::as_str) == Some(expected_client_id)
            } else {
                true
            }
        }
        _ => false,
    };
    if !aud_ok {
        bail!("id_token audience 与签发的 client_id 不匹配");
    }

    let exp = payload.get("exp").and_then(Value::as_i64).context("id_token 缺少 exp")?;
    if now_secs >= exp + CLOCK_SKEW_SECS {
        bail!("id_token 已过期");
    }
    if let Some(nbf) = payload.get("nbf").and_then(Value::as_i64)
        && now_secs + CLOCK_SKEW_SECS < nbf
    {
        bail!("id_token 尚未生效");
    }

    let nonce = payload.get("nonce").and_then(Value::as_str).unwrap_or_default();
    if nonce != expected_nonce {
        bail!("id_token nonce 校验失败");
    }

    let subject = payload
        .get("sub")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("id_token 缺少有效的 sub")?
        .to_string();

    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/https:~1~1api.openai.com~1profile/email").and_then(Value::as_str))
        .map(str::trim)
        .unwrap_or_default()
        .to_string();

    Ok(VerifiedIdClaims { subject, email })
}

fn is_terminal_refresh_error(err_code: &str) -> bool {
    matches!(
        err_code,
        "invalid_grant"
            | "invalid_refresh_token"
            | "token_expired"
            | "refresh_token_expired"
            | "refresh_token_invalidated"
            | "refresh_token_reused"
    )
}

fn parse_oauth_error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error")
        .and_then(|e| {
            e.as_str()
                .or_else(|| e.get("code").and_then(Value::as_str))
                .or_else(|| e.get("type").and_then(Value::as_str))
        })
        .or_else(|| v.get("code").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

enum RefreshFailure {
    TerminalToken(String),
    InvalidClient(String),
    Other(String),
}

async fn refresh_tokens_inner(
    client: &reqwest::Client,
    previous: &OpenAiSiwcCreds,
) -> std::result::Result<OpenAiSiwcCreds, RefreshFailure> {
    if !previous.has_saved_client() {
        return Err(RefreshFailure::InvalidClient("缺少已签发的 SIWC client_id，请重新登录".into()));
    }
    let resp = client
        .post(TOKEN_URL)
        .header("Accept", "application/json")
        .form(&[
            ("grant_type", "refresh_token"),
            ("client_id", previous.client_id.as_str()),
            ("refresh_token", previous.refresh_token.as_str()),
            ("resource", RESOURCE),
        ])
        .send()
        .await
        .map_err(|e| RefreshFailure::Other(format!("刷新 SIWC OAuth Token 网络失败：{e}")))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        let code = parse_oauth_error_code(&text);
        if code.as_deref() == Some("invalid_client") {
            return Err(RefreshFailure::InvalidClient(format!(
                "SIWC 客户端注册已失效（invalid_client），请点击「切换账号」重新注册：{}",
                truncate(&text, 200)
            )));
        }
        if code.as_deref().is_some_and(is_terminal_refresh_error) {
            return Err(RefreshFailure::TerminalToken(format!(
                "ChatGPT (SIWC) 登录已失效（{}），请重新登录：{}",
                code.as_deref().unwrap_or(""),
                truncate(&text, 200)
            )));
        }
        return Err(RefreshFailure::Other(format!(
            "刷新 SIWC Token 失败（HTTP {status}）：{}",
            truncate(&text, 300)
        )));
    }

    let tokens: SiwcTokenResponse = resp
        .json()
        .await
        .map_err(|e| RefreshFailure::Other(format!("解析 SIWC 刷新 Token 响应失败：{e}")))?;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let scopes = {
        let parsed = extract_granted_scopes(tokens.scope.as_deref(), &tokens.access_token);
        if parsed.is_empty() { previous.scopes.clone() } else { parsed }
    };
    let expires_at_ms = compute_expires_at_ms(tokens.expires_in, &tokens.access_token, now_ms);
    let earliest_refresh_at_ms = parse_earliest_refresh_at_ms(tokens.earliest_refresh_at.as_ref());

    Ok(OpenAiSiwcCreds {
        client_id: previous.client_id.clone(),
        ext_agent_host_id: previous.ext_agent_host_id.clone(),
        subject: previous.subject.clone(),
        email: previous.email.clone(),
        id_token: tokens
            .id_token
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| previous.id_token.clone()),
        access_token: tokens.access_token,
        refresh_token: tokens
            .refresh_token
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| previous.refresh_token.clone()),
        scopes,
        expires_at_ms,
        earliest_refresh_at_ms,
        updated_at_ms: now_ms,
    })
}

/// 确保 SIWC 凭据的 `access_token` 有效且具备 `chatgpt.tokens.use.direct` 权限。
/// 刷新前加跨进程独占文件锁并重读凭据管理器，避免多会话并发消耗轮换型 refresh_token。
pub async fn ensure_valid_creds(
    card_id: &str,
    creds: &mut OpenAiSiwcCreds,
    client: &reqwest::Client,
    force: bool,
) -> Result<()> {
    if !creds.is_logged_in() {
        bail!("ChatGPT (SIWC) 卡 {card_id} 还没有登录");
    }
    if !creds.has_plan_usage() {
        bail!("ChatGPT (SIWC) 卡 {card_id} 未授权使用 ChatGPT 套餐（缺少 {PLAN_USAGE_SCOPE}），请在模型卡里重新授权");
    }
    if !force && !creds.access_token.is_empty() && !creds.is_expiring_soon() {
        return Ok(());
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force
        && !creds.access_token.is_empty()
        && creds.expires_at_ms > now_ms
        && creds.earliest_refresh_at_ms > now_ms
    {
        return Ok(());
    }

    let _lock = oauth::acquire_refresh_lock(card_id).await?;

    if let Ok(Some(stored)) = load_creds(card_id) {
        let stored_usable = !stored.access_token.is_empty() && !stored.is_expiring_soon() && stored.has_plan_usage();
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
        bail!("ChatGPT (SIWC) 卡 {card_id} 缺少 refresh_token，请重新登录");
    }

    match refresh_tokens_inner(client, creds).await {
        Ok(updated) => {
            *creds = updated;
            save_creds(card_id, creds)?;
            if !creds.has_plan_usage() {
                bail!("ChatGPT (SIWC) 卡 {card_id} 刷新后缺少 {PLAN_USAGE_SCOPE} 权限，请重新授权");
            }
            Ok(())
        }
        Err(RefreshFailure::TerminalToken(msg)) => {
            // 按 SIWC 规范：仅在确认 refresh_token 终态失效时清理令牌，保留已签发的 client_id 便于续签
            creds.access_token.clear();
            creds.refresh_token.clear();
            creds.scopes.clear();
            creds.expires_at_ms = 0;
            creds.updated_at_ms = chrono::Utc::now().timestamp_millis();
            let _ = save_creds(card_id, creds);
            bail!("{msg}");
        }
        Err(RefreshFailure::InvalidClient(msg)) | Err(RefreshFailure::Other(msg)) => {
            bail!("{msg}");
        }
    }
}

// ---------- 模型列表拉取（GET https://api.openai.com/v1/models） ----------

pub async fn fetch_models(card_id: &str, global: &Global) -> Result<Vec<String>> {
    let mut creds = load_creds(card_id)?
        .filter(|c| c.is_logged_in())
        .with_context(|| format!("ChatGPT (SIWC) 卡 {card_id} 还没有登录"))?;
    let client = build_http_client(global, Duration::from_secs(15))?;
    ensure_valid_creds(card_id, &mut creds, &client, false).await?;

    let resp = send_models_req(&client, &creds.access_token).await?;
    let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        ensure_valid_creds(card_id, &mut creds, &client, true).await?;
        send_models_req(&client, &creds.access_token).await?
    } else {
        resp
    };

    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!("拉取 SIWC 模型列表失败（HTTP {status}）：{}", truncate(&text, 300));
    }
    let v: Value = serde_json::from_str(&text).context("SIWC 模型列表返回的不是 JSON")?;
    Ok(parse_siwc_models(&v))
}

async fn send_models_req(client: &reqwest::Client, access_token: &str) -> Result<reqwest::Response> {
    client
        .get(MODELS_URL)
        .bearer_auth(access_token)
        .send()
        .await
        .context("请求 SIWC 模型列表失败")
}

/// 解析 `GET https://api.openai.com/v1/models` 返回的模型清单。
/// 优先按 SIWC 文档格式读 `models` 数组，保留 `visibility == "list"` 且维持服务端排序；
/// 同时兼容不含 `visibility` 或返回标准 `{ "data": [{ "id": ... }] }` 的情形。
pub fn parse_siwc_models(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(arr) = v.get("models").and_then(Value::as_array) {
        let has_visibility = arr.iter().any(|item| item.get("visibility").and_then(Value::as_str).is_some());
        for item in arr {
            if has_visibility && item.get("visibility").and_then(Value::as_str) != Some("list") {
                continue;
            }
            let id = if let Some(s) = item.as_str() {
                Some(s.trim())
            } else {
                ["slug", "id", "model", "name"]
                    .iter()
                    .find_map(|k| item.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
            };
            if let Some(id) = id.filter(|s| !s.is_empty())
                && seen.insert(id.to_string())
            {
                out.push(id.to_string());
            }
        }
        return out;
    }

    if let Some(arr) = v.get("data").and_then(Value::as_array) {
        for item in arr {
            let id = ["id", "slug", "model", "name"]
                .iter()
                .find_map(|k| item.get(*k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
            if let Some(id) = id
                && seen.insert(id.to_string())
            {
                out.push(id.to_string());
            }
        }
    }

    out
}

// ---------- 辅助函数 ----------

fn extract_granted_scopes(response_scope: Option<&str>, access_token: &str) -> Vec<String> {
    let raw = response_scope
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            jwt_payload_json(access_token)
                .and_then(|v| v.get("scope").and_then(Value::as_str).map(String::from))
        })
        .unwrap_or_default();

    let mut seen = HashSet::new();
    let mut scopes = Vec::new();
    for s in raw.split_whitespace() {
        if seen.insert(s.to_string()) {
            scopes.push(s.to_string());
        }
    }
    scopes
}

fn compute_expires_at_ms(expires_in: Option<i64>, access_token: &str, now_ms: i64) -> i64 {
    if let Some(secs) = expires_in.filter(|&s| s > 0) {
        return now_ms + secs * 1000;
    }
    if let Some(exp) = jwt_payload_json(access_token).and_then(|v| v.get("exp").and_then(Value::as_i64)) {
        return exp * 1000;
    }
    now_ms + 3600 * 1000
}

fn parse_earliest_refresh_at_ms(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|x| if x > 10_000_000_000 { x } else { x * 1000 })
            .unwrap_or(0),
        Some(Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s.trim())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or(0),
        _ => 0,
    }
}

fn jwt_payload_json(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let bytes = base64url_decode(payload_b64)?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn authorize_url_dynamic_registration_includes_agent_name_hint_and_matches_rfc7636() {
        let url = build_authorize_url(&AuthorizeOptions {
            client_id: DYNAMIC_CLIENT_ID,
            is_new_registration: true,
            ext_agent_host_id: "urn:uuid:11111111-2222-4333-8444-555555555555",
            redirect_uri: "http://127.0.0.1:54321/auth/callback",
            state: "st_1",
            nonce: "nc_1",
            code_verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
            login_hint: Some("a@b.com"),
            force_consent: true,
        });
        assert!(url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
        assert!(url.contains("client_id=dynamic_agent_client"));
        assert!(url.contains("agent_name_hint=Clade"));
        assert!(url.contains("ext_agent_host_id=urn%3Auuid%3A11111111-2222-4333-8444-555555555555"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Fauth%2Fcallback"));
        assert!(url.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
        assert!(url.contains("scope=openid+profile+email+offline_access+resource.invoke+chatgpt.tokens.use.direct"));
        assert!(url.contains("code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
        assert!(url.contains("nonce=nc_1"));
        assert!(!url.contains("id_token_hint="));
        assert!(!url.contains("login_hint="));
        assert!(!url.contains("prompt="));
    }

    #[test]
    fn authorize_url_reauth_omits_agent_name_hint_and_supports_login_hint_and_consent() {
        let url = build_authorize_url(&AuthorizeOptions {
            client_id: "oaiapp_abc123",
            is_new_registration: false,
            ext_agent_host_id: "urn:uuid:11111111-2222-4333-8444-555555555555",
            redirect_uri: "http://127.0.0.1:54322/auth/callback",
            state: "st_2",
            nonce: "nc_2",
            code_verifier: "ver_2",
            login_hint: Some("user@example.com"),
            force_consent: true,
        });
        assert!(url.contains("client_id=oaiapp_abc123"));
        assert!(!url.contains("agent_name_hint="));
        assert!(!url.contains("id_token_hint="));
        assert!(url.contains("login_hint=user%40example.com"));
        assert!(url.contains("prompt=consent"));
    }

    #[test]
    fn token_exchange_sends_exact_form_and_accept_header() {
        use axum::{body::Bytes, http::HeaderMap, routing::post, Router};
        use std::sync::{Arc, Mutex};

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let captured: Arc<Mutex<Option<(String, String, String)>>> = Arc::new(Mutex::new(None));
            let cap_clone = captured.clone();
            let app = Router::new().route(
                "/token",
                post(move |headers: HeaderMap, body: Bytes| {
                    let cap = cap_clone.clone();
                    async move {
                        let ct = headers
                            .get("content-type")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        let accept = headers
                            .get("accept")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_string();
                        *cap.lock().unwrap() = Some((ct, accept, String::from_utf8_lossy(&body).into_owned()));
                        axum::Json(json!({
                            "access_token": "at_1",
                            "refresh_token": "rt_1",
                            "id_token": "id_1",
                            "expires_in": 3600,
                            "scope": REQUESTED_SCOPES
                        }))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });

            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let res = exchange_code_for_tokens_inner(
                &client,
                &format!("http://127.0.0.1:{port}/token"),
                "oaiapp_123",
                "ac_code_xyz",
                "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                "http://127.0.0.1:54321/auth/callback",
            )
            .await
            .ok()
            .unwrap();
            assert_eq!(res.access_token, "at_1");

            let (ct, accept, body) = captured.lock().unwrap().clone().unwrap();
            assert!(ct.starts_with("application/x-www-form-urlencoded"), "{ct}");
            assert_eq!(accept, "application/json");
            assert_eq!(
                body,
                "grant_type=authorization_code&client_id=oaiapp_123&code=ac_code_xyz&code_verifier=dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk&redirect_uri=http%3A%2F%2F127.0.0.1%3A54321%2Fauth%2Fcallback&resource=https%3A%2F%2Fapi.openai.com%2Fv1"
            );
        });
    }

    #[test]
    fn resolve_callback_client_id_enforces_registration_and_reauth_rules() {
        let mut p = HashMap::new();
        p.insert("code".into(), "c1".into());
        p.insert("client_id".into(), "oaiapp_new".into());
        p.insert("iss".into(), ISSUER.into());
        let (code, cid) = resolve_callback_client_id(&p, true, None).unwrap();
        assert_eq!(code, "c1");
        assert_eq!(cid, "oaiapp_new");

        // 新注册缺少 client_id 或返回占位值必须拒绝
        let mut bad = HashMap::new();
        bad.insert("code".into(), "c1".into());
        assert!(resolve_callback_client_id(&bad, true, None).is_err());
        bad.insert("client_id".into(), DYNAMIC_CLIENT_ID.into());
        assert!(resolve_callback_client_id(&bad, true, None).is_err());

        // 续签允许省略 client_id，但若返回不同 client_id 必须拒绝
        let mut reauth = HashMap::new();
        reauth.insert("code".into(), "c2".into());
        let (_, cid2) = resolve_callback_client_id(&reauth, false, Some("oaiapp_saved")).unwrap();
        assert_eq!(cid2, "oaiapp_saved");

        reauth.insert("client_id".into(), "oaiapp_other".into());
        assert!(resolve_callback_client_id(&reauth, false, Some("oaiapp_saved")).is_err());

        // issuer 不匹配必须拒绝
        let mut bad_iss = p.clone();
        bad_iss.insert("iss".into(), "https://evil.example".into());
        assert!(resolve_callback_client_id(&bad_iss, true, None).is_err());
    }

    #[test]
    fn parse_siwc_models_filters_visibility_and_preserves_order() {
        let v = json!({
            "models": [
                { "slug": "gpt-6.2-sol", "display_name": "GPT-6.2 Sol", "visibility": "list" },
                { "slug": "internal-hidden", "display_name": "Hidden", "visibility": "hide" },
                { "slug": "gpt-5.4", "display_name": "GPT-5.4", "visibility": "list" },
                { "slug": "gpt-6.2-sol", "display_name": "Dup", "visibility": "list" }
            ]
        });
        assert_eq!(parse_siwc_models(&v), vec!["gpt-6.2-sol", "gpt-5.4"]);

        let fallback = json!({
            "data": [
                { "id": "gpt-5.4" },
                { "id": "o4-mini" }
            ]
        });
        assert_eq!(parse_siwc_models(&fallback), vec!["gpt-5.4", "o4-mini"]);
    }

    #[test]
    fn verify_id_token_validates_rs256_signature_and_claims() {
        const TEST_N: &str = "6RfRV1qP_pRjOdl31-kx9VDMrtGFK1jAryX-WrReLqJbccL_kiUpeZENM6EuvLS-4xChN-Lqu_kRtSuEDZdlLEMdB3NoFa-BDOlVsBa43-fRItcsnid399K9hssLWVbALibS0jjgDaeg56P7Teu7klPWolVEKYn3FRSK9JBhEaoSirWt01O45Dsz2kuGrTjCEBn3pp_gx12eYkJ9mp-nSjdBz1bMY7Ort1PDgP_-NLcQ5z292EklM7fJDPw5Fnhr3E2QMEqx-13llKr43YyUTUqSaMAClj0ZLpMLdfjERD9fbGUAD1bhSL57TugcaNNdJNolTJLhBWR65cVK-oyeFQ";
        const TEST_E: &str = "AQAB";
        const JWT_VALID: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkLTEifQ.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6Im9haWFwcF90ZXN0Iiwic3ViIjoidXNlcl80MiIsImVtYWlsIjoic2l3Y0BleGFtcGxlLmNvbSIsIm5vbmNlIjoibm9uY2VfeHl6IiwiZXhwIjoyMDAwMDAwMDAwLCJuYmYiOjE4MDAwMDAwMDB9.hff752mz1UAy7JonU508T4xj59xNSoSUhpvdx_prjGiB7B_OvUYsZdstnSkd3Bq3GUMizjt1Pc4cavDgqJblOW0NpP1GQJmx7PikIFzfmw_4YVDxhLgX3JMHgwNBI00HlhZEq9UIT7aqioEjPOldK1kkOOIHEwLySlfqTmANr8KzRxXTrL5YvlLy3BHNdvMtXfghJLpsmfe-JSdmFzQuCnkv8_xroDQngstZGRa4Y_aXNTgAbW4eX5vFUaZwsUbyBEUCn5eKVpwmUBqDchXOsjjrp-4sIMiY2dAwmwIFTct13HIRwqC0RSkI-DfLH7jYNfOqHGddh3rLDF-hPDHI0A";
        const JWT_MULTI_AUD: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkLTEifQ.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6WyJvYWlhcHBfdGVzdCIsIm90aGVyIl0sImF6cCI6Im9haWFwcF90ZXN0Iiwic3ViIjoidXNlcl80MiIsImVtYWlsIjoic2l3Y0BleGFtcGxlLmNvbSIsIm5vbmNlIjoibm9uY2VfeHl6IiwiZXhwIjoyMDAwMDAwMDAwfQ.nWA0L_dSlfaBSrXrsSGdqb13ZaKIdvapdQ-sH9o23xx99Puqtuyipi1DB-u0rgW9vDoamIF8lWLaRtwcc08pm9FrXabtoOD3qJDtSTGBDPhPl7XM021OcFOL7FdkqwVInbkuDg-QdNLMm6yxVrxi3gkpeZgQQwpb_Jyk-GvW1_LjVrrIp4wdIk-aH9tTDuwswfb08-qjdXqmobcSjo3_U7AkW-856pI8mWtvq34-c2Alx0npkwS9DG3XbkX0fiUlT4SYVxeQXKz2J3gfY3eog5anOh70bV-DAz_teuxKOTjwPUtl5cPE0H5sc6ncHfx3XS5CTbt4aYjxPLhphJQEEQ";
        const JWT_BAD_ISS: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3Qta2lkLTEifQ.eyJpc3MiOiJodHRwczovL2V2aWwuZXhhbXBsZSIsImF1ZCI6Im9haWFwcF90ZXN0Iiwic3ViIjoidXNlcl80MiIsIm5vbmNlIjoibm9uY2VfeHl6IiwiZXhwIjoyMDAwMDAwMDAwfQ.K1sqWPOOpcNMyJlTiRDZ_oAImwB08xcVXkl61yDEDNyROriNroV6UFev-0KJaZ2GE8YVnRW0siXo1iV3gLOmpgG6GFa-VjnjQ-vL8RsQ666RVeATog2QUBJWx2rYzYaXyUEWoEvu8zyMfNJFjHfdoNzBAFCK1FR2PFPlgKh9v-hfav7AtJ_jMEYphKfP-ZcDJ4NY2Nr9XHs3aLfivysvMkvrKCkVwJVy5EPfgAnK76z3v7WsKNQGyjwEhHBUGl-qyVz2jhNNwL4L3O2KhMgUt2xKMC0rvyRHDS2TCajMuPnjNesYWxQ4hIDCLv7SPs645aIi6Yez3BS5wtOYPk2erA";

        let jwks = json!({
            "keys": [{
                "kty": "RSA",
                "kid": "test-kid-1",
                "use": "sig",
                "alg": "RS256",
                "n": TEST_N,
                "e": TEST_E
            }]
        })
        .to_string();

        // 1. 合法 RS256 签名 + 全部声明匹配
        let claims = verify_id_token_with_jwks_str(JWT_VALID, &jwks, "oaiapp_test", "nonce_xyz", 1_900_000_000).unwrap();
        assert_eq!(claims.subject, "user_42");
        assert_eq!(claims.email, "siwc@example.com");

        // 2. 多 audience 时校验 azp
        let claims2 = verify_id_token_with_jwks_str(JWT_MULTI_AUD, &jwks, "oaiapp_test", "nonce_xyz", 1_900_000_000).unwrap();
        assert_eq!(claims2.subject, "user_42");
        assert!(verify_id_token_with_jwks_str(JWT_MULTI_AUD, &jwks, "other", "nonce_xyz", 1_900_000_000).is_err());

        // 3. 篡改签名必须失败（修改签名段首字符，避开 base64url 末字符未用低位）
        let mut tampered_bytes = JWT_VALID.as_bytes().to_vec();
        let sig_start = JWT_VALID.rfind('.').unwrap() + 1;
        tampered_bytes[sig_start] = if tampered_bytes[sig_start] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(tampered_bytes).unwrap();
        assert!(verify_id_token_with_jwks_str(&tampered, &jwks, "oaiapp_test", "nonce_xyz", 1_900_000_000).is_err());

        // 4. 错误 audience / nonce / 过期 / 未生效 / 错误 issuer 必须失败
        assert!(verify_id_token_with_jwks_str(JWT_VALID, &jwks, "oaiapp_wrong", "nonce_xyz", 1_900_000_000).is_err());
        assert!(verify_id_token_with_jwks_str(JWT_VALID, &jwks, "oaiapp_test", "nonce_wrong", 1_900_000_000).is_err());
        assert!(verify_id_token_with_jwks_str(JWT_VALID, &jwks, "oaiapp_test", "nonce_xyz", 2_000_000_100).is_err());
        assert!(verify_id_token_with_jwks_str(JWT_VALID, &jwks, "oaiapp_test", "nonce_xyz", 1_799_999_900).is_err());
        assert!(verify_id_token_with_jwks_str(JWT_BAD_ISS, &jwks, "oaiapp_test", "nonce_xyz", 1_900_000_000).is_err());

        // 5. 空 JWKS 与非 RS256 算法必须拒绝
        assert!(verify_id_token_with_jwks_str(JWT_VALID, r#"{"keys":[]}"#, "oaiapp_test", "nonce_xyz", 1_900_000_000).is_err());
        let hs256_jwt = format!(
            "{}.{}.{}",
            base64url_encode(br#"{"alg":"HS256","kid":"test-kid-1"}"#),
            base64url_encode(br#"{"iss":"https://auth.openai.com"}"#),
            base64url_encode(b"sig")
        );
        assert!(verify_id_token_with_jwks_str(&hs256_jwt, &jwks, "oaiapp_test", "nonce_xyz", 1_900_000_000).is_err());
    }

    #[test]
    fn creds_auth_status_reflects_plan_usage_and_saved_client() {
        let active = OpenAiSiwcCreds {
            client_id: "oaiapp_1".into(),
            email: "a@b.com".into(),
            access_token: "at".into(),
            refresh_token: "rt".into(),
            scopes: vec!["openid".into(), PLAN_USAGE_SCOPE.into()],
            ..Default::default()
        };
        let st = active.to_auth_status();
        assert!(st.logged_in);
        assert_eq!(st.plan_usage_enabled, Some(true));
        assert_eq!(st.saved_client, None);

        let no_plan = OpenAiSiwcCreds {
            scopes: vec!["openid".into(), "email".into()],
            ..active.clone()
        };
        let st2 = no_plan.to_auth_status();
        assert!(st2.logged_in);
        assert_eq!(st2.plan_usage_enabled, Some(false));

        let signed_out = OpenAiSiwcCreds {
            client_id: "oaiapp_1".into(),
            email: "a@b.com".into(),
            ..Default::default()
        };
        let st3 = signed_out.to_auth_status();
        assert!(!st3.logged_in);
        assert_eq!(st3.saved_client, Some(true));
        assert_eq!(st3.plan_usage_enabled, None);
    }

    #[test]
    fn terminal_refresh_error_detection_matches_siwc_spec() {
        for code in [
            "invalid_grant",
            "invalid_refresh_token",
            "token_expired",
            "refresh_token_expired",
            "refresh_token_invalidated",
            "refresh_token_reused",
        ] {
            assert!(is_terminal_refresh_error(code));
        }
        assert!(!is_terminal_refresh_error("temporarily_unavailable"));
        assert_eq!(parse_oauth_error_code(r#"{"error":"invalid_grant"}"#).as_deref(), Some("invalid_grant"));
        assert_eq!(parse_oauth_error_code(r#"{"error":{"code":"refresh_token_reused"}}"#).as_deref(), Some("refresh_token_reused"));
    }
}
