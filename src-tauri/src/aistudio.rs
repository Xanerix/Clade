//! AI Studio 网页账户卡：凭据存 Windows 凭据管理器，生成请求交给 AIStudio2API 的 CLI sidecar。
//!
//! 这里只负责账户导入、模型目录、sidecar 生命周期和凭据写回；WAA proof、MakerSuite 编码、
//! 流式解码与 Anthropic 适配都在 sidecar 里完成。协议是未公开的，sidecar 升级后可能失效。

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{core, gateway};

/// 卡的凭据：整份 Playwright storage state 原样保存，sidecar 运行时会更新它。
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct AiStudioCreds {
    pub email: String,
    pub locale: String,
    pub timezone: String,
    pub auth_user: u8,
    /// `storage-state.json` 的 JSON 文本
    pub storage_state: String,
    /// Free / Pro / Ultra / Plus，来自 sidecar 的账户目录
    pub tier: String,
}

pub fn load_creds(card_id: &str) -> Result<Option<AiStudioCreds>> {
    crate::oauth::load_creds_json(card_id)
}

fn save_creds(card_id: &str, creds: &AiStudioCreds) -> Result<()> {
    crate::oauth::save_creds_json(card_id, creds)
}

pub fn logout(card_id: &str) -> Result<()> {
    crate::oauth::delete_creds(card_id)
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

/// 一次 Cookie 扫描识别出的 Google 账号。
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CookieChoice {
    pub email: String,
    pub auth_user: u8,
    pub benefit_tier: String,
    pub restricted: String,
    pub device_bound: bool,
}

/// 只跑管理接口的临时 sidecar：不启动生成服务，用来扫描 Cookie、列 Chrome Profile 或导入 Chrome 账户。
struct AdminSidecar {
    child: Child,
    port: u16,
    key: String,
    temp: PathBuf,
    auth: PathBuf,
}

impl AdminSidecar {
    fn start(global: &core::Global) -> Result<Self> {
        let exe = find_sidecar().context("找不到 aistudio2api.exe，先运行 bun run build:aistudio-sidecar")?;
        let temp = temp_dir("admin");
        let auth = temp.join("auth");
        std::fs::create_dir_all(&auth)?;
        let port = free_port()?;
        let preview = free_port()?;
        let key = uuid::Uuid::new_v4().simple().to_string();
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&temp)
            .arg("-open-ui=false")
            .env("LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .env("PREVIEW_LISTEN_ADDR", format!("127.0.0.1:{preview}"))
            .env("AISTUDIO_AUTH_STATES", &auth)
            .env("PROXY_API_KEY", &key)
            .env("AUTO_START", "false")
            .env("LOG_FILE", "false")
            .env("WAA_BACKEND", "spidermonkey")
            .env("HIDE_DOCK_ICON", "true")
            .env("ADMIN_AUTH_ENABLED", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        apply_proxy_env(&mut cmd, global, false);
        hide_window(&mut cmd);
        let child = cmd.spawn().with_context(|| format!("启动 {} 失败", exe.display()))?;
        let sidecar = Self { child, port, key, temp, auth };
        sidecar.wait_health()?;
        Ok(sidecar)
    }

    fn wait_health(&self) -> Result<()> {
        let client = local_client()?;
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(20) {
            if let Ok(resp) = client.get(format!("http://127.0.0.1:{}/health", self.port)).send()
                && resp.status().is_success()
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        bail!("sidecar 管理服务没有就绪")
    }

    fn request(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Result<Value> {
        let client = local_client()?;
        let mut req = client
            .request(method, format!("http://127.0.0.1:{}{path}", self.port))
            .header("Authorization", format!("Bearer {}", self.key))
            .timeout(Duration::from_secs(240));
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().with_context(|| format!("连接 sidecar {path} 失败"))?;
        let status = resp.status();
        let text = resp.text().unwrap_or_default();
        if !status.is_success() {
            bail!("sidecar {path} 返回 HTTP {}：{}", status.as_u16(), tail(&text, 800));
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("解析 sidecar {path} 响应失败"))
    }

    fn get(&self, path: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, path, None)
    }

    fn post(&self, path: &str, body: Value) -> Result<Value> {
        self.request(reqwest::Method::POST, path, Some(body))
    }

    fn auth_dir(&self) -> &Path {
        &self.auth
    }
}

impl Drop for AdminSidecar {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.temp);
    }
}

fn discover_proxy(global: &core::Global) -> String {
    match core::resolve_proxy(global) {
        gateway::Proxy::Set { http, .. } => http,
        _ => String::new(),
    }
}

/// 用 sidecar 的 discover 接口列出 Cookie 里同时登录的 Google 账号；不改任何账户。
pub fn discover_cookies(source: &str, global: &core::Global) -> Result<Vec<CookieChoice>> {
    let raw = if Path::new(source).is_file() {
        std::fs::read_to_string(source).with_context(|| format!("读取 Cookie 文件 {source} 失败"))?
    } else {
        source.to_string()
    };
    let cookies = normalize_cookie_input(&raw);
    if cookies.trim().is_empty() {
        bail!("Cookie 内容为空");
    }
    let sidecar = AdminSidecar::start(global)?;
    let v = sidecar.post(
        "/api/accounts/import/cookies/discover",
        json!({"cookies": cookies, "proxy": discover_proxy(global)}),
    )?;
    let mut out = Vec::new();
    for item in v.get("accounts").and_then(Value::as_array).cloned().unwrap_or_default() {
        let email = item.get("email").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        if email.is_empty() {
            continue;
        }
        out.push(CookieChoice {
            email,
            auth_user: item.get("auth_user").and_then(Value::as_u64).unwrap_or(0).min(9) as u8,
            benefit_tier: item.get("benefit_tier").and_then(Value::as_str).unwrap_or_default().to_string(),
            restricted: item.get("restricted").and_then(Value::as_str).unwrap_or_default().to_string(),
            device_bound: item.get("device_bound").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    Ok(out)
}

/// 本机 Chrome Profile 中已登录的 Google 账户。
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ChromeProfile {
    pub id: String,
    pub profile: String,
    pub display_name: String,
    pub email: String,
    pub imported: bool,
    pub benefit_tier: String,
    pub restricted: String,
}

pub fn chrome_profiles(global: &core::Global) -> Result<Vec<ChromeProfile>> {
    let sidecar = AdminSidecar::start(global)?;
    let v = sidecar.get("/api/accounts/import/chrome")?;
    let mut out = Vec::new();
    for item in v.get("profiles").and_then(Value::as_array).cloned().unwrap_or_default() {
        let id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
        if id.is_empty() {
            continue;
        }
        out.push(ChromeProfile {
            id,
            profile: item.get("profile").and_then(Value::as_str).unwrap_or_default().to_string(),
            display_name: item.get("display_name").and_then(Value::as_str).unwrap_or_default().to_string(),
            email: item.get("email").and_then(Value::as_str).unwrap_or_default().to_string(),
            imported: item.get("imported").and_then(Value::as_bool).unwrap_or(false),
            benefit_tier: item.get("benefit_tier").and_then(Value::as_str).unwrap_or_default().to_string(),
            restricted: item.get("restricted").and_then(Value::as_str).unwrap_or_default().to_string(),
        });
    }
    Ok(out)
}

/// 从本机 Chrome Profile 导入账户；保存的 storage state 带 OAuth 与 DBSC 材料，后续由 sidecar 自动续签。
pub fn import_chrome(card_id: &str, profile_id: &str, email: &str, global: &core::Global) -> Result<AiStudioCreds> {
    let sidecar = AdminSidecar::start(global)?;
    let v = sidecar.post(
        "/api/accounts/import/chrome",
        json!({
            "accounts": [{"id": profile_id, "email": email}],
            "proxy": discover_proxy(global),
            "locale": "",
            "timezone": "",
        }),
    )?;
    let task_id = v
        .pointer("/task/id")
        .and_then(Value::as_str)
        .context("sidecar 没有返回 Chrome 导入任务")?
        .to_string();
    let deadline = Instant::now() + Duration::from_secs(240);
    let mut label = email.to_string();
    loop {
        if Instant::now() >= deadline {
            bail!("导入 Chrome 账户超时");
        }
        let tasks = sidecar.get("/api/accounts/tasks")?;
        if let Some(task) = tasks
            .get("tasks")
            .and_then(Value::as_array)
            .and_then(|items| items.iter().find(|t| t.get("id").and_then(Value::as_str) == Some(task_id.as_str())))
            && let Some(item) = task.get("items").and_then(Value::as_array).and_then(|items| items.first())
        {
            if let Some(value) = item.get("label").and_then(Value::as_str).filter(|value| !value.is_empty()) {
                label = value.to_string();
            }
            match item.get("state").and_then(Value::as_str).unwrap_or_default() {
                "done" => break,
                "failed" => bail!("导入 Chrome 账户失败：{}", item.get("error").and_then(Value::as_str).unwrap_or("未知错误")),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let dir = find_account_dir(sidecar.auth_dir(), &label)?;
    let account: AccountFile = std::fs::read_to_string(dir.join("account.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(AccountFile { label: label.clone(), locale: String::new(), timezone: String::new(), auth_user: 0 });
    let storage = std::fs::read_to_string(dir.join("storage-state.json"))
        .with_context(|| format!("读取 {} 的 storage-state.json 失败", dir.display()))?;
    let tier = sidecar
        .get("/api/accounts")
        .ok()
        .and_then(|v| {
            v.get("accounts").and_then(Value::as_array).and_then(|accounts| {
                accounts
                    .iter()
                    .find(|a| a.get("id").and_then(Value::as_str).is_some_and(|id| id.eq_ignore_ascii_case(&label)))
                    .and_then(|a| a.get("benefit_tier"))
                    .and_then(Value::as_str)
                    .map(String::from)
            })
        })
        .unwrap_or_default();
    let creds = AiStudioCreds {
        email: if account.label.trim().is_empty() { label } else { account.label },
        locale: account.locale,
        timezone: account.timezone,
        auth_user: account.auth_user,
        storage_state: storage,
        tier,
    };
    save_creds(card_id, &creds)?;
    Ok(creds)
}

fn find_account_dir(auth: &Path, preferred: &str) -> Result<PathBuf> {
    let direct = auth.join(preferred);
    if direct.join("storage-state.json").is_file() {
        return Ok(direct);
    }
    let mut found = Vec::new();
    for entry in std::fs::read_dir(auth).with_context(|| format!("读取 {} 失败", auth.display()))? {
        let entry = entry?;
        let dir = entry.path();
        if dir.is_dir() && dir.join("storage-state.json").is_file() {
            found.push(dir);
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("Chrome 导入没有写出账户目录"),
        _ => bail!("Chrome 导入了多个账户，但没有找到 {preferred}"),
    }
}

#[derive(Deserialize)]
struct AccountFile {
    #[serde(default)]
    label: String,
    #[serde(default)]
    locale: String,
    #[serde(default)]
    timezone: String,
    #[serde(default)]
    auth_user: u8,
}

/// 用 sidecar 的 `setup` 解析 Cookie、识别邮箱、校验访问，再把账户目录读成凭据。
pub fn import_cookies(card_id: &str, source: &str, email: Option<&str>, auth_user: u8, global: &core::Global) -> Result<AiStudioCreds> {
    let raw = if Path::new(source).is_file() {
        std::fs::read_to_string(source).with_context(|| format!("读取 Cookie 文件 {source} 失败"))?
    } else {
        source.to_string()
    };
    let raw = normalize_cookie_input(&raw);
    if raw.trim().is_empty() {
        bail!("Cookie 内容为空");
    }
    let exe = find_sidecar().context("找不到 aistudio2api.exe，先运行 bun run build:aistudio-sidecar")?;
    let temp = temp_dir("import");
    let auth = temp.join("auth");
    std::fs::create_dir_all(&auth)?;
    let file = temp.join("cookies.txt");
    std::fs::write(&file, raw)?;

    let mut cmd = Command::new(&exe);
    cmd.current_dir(&temp)
        .env("AISTUDIO_AUTH_STATES", &auth)
        .arg("setup")
        .arg("--cookie-file")
        .arg(&file);
    if let Some(email) = email.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--email").arg(email);
    }
    cmd.arg("--authuser").arg(auth_user.min(9).to_string());
    apply_proxy_env(&mut cmd, global, true);
    hide_window(&mut cmd);
    let out = cmd.output().with_context(|| format!("运行 {} setup 失败", exe.display()))?;
    if !out.status.success() {
        let text = String::from_utf8_lossy(&out.stderr);
        let text: String = text.chars().rev().take(2000).collect::<String>().chars().rev().collect();
        let _ = std::fs::remove_dir_all(&temp);
        bail!("导入 Cookie 失败：{text}");
    }

    let mut accounts = read_account_dirs(&auth)?;
    if accounts.len() != 1 {
        let found: Vec<String> = accounts.iter().map(|(email, _)| email.clone()).collect();
        let _ = std::fs::remove_dir_all(&temp);
        if accounts.is_empty() {
            bail!("sidecar 没有写出账户目录");
        }
        bail!("Cookie 里有多个 Google 账户（{}），请在表单里填写要使用的邮箱", found.join("、"));
    }
    let (dir_email, dir) = accounts.remove(0);
    let account: AccountFile = std::fs::read_dir(&dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .find(|e| e.file_name() == "account.json")
        .and_then(|e| std::fs::read_to_string(e.path()).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(AccountFile { label: dir_email.clone(), locale: String::new(), timezone: String::new(), auth_user: 0 });
    let storage = std::fs::read_to_string(dir.join("storage-state.json")).with_context(|| format!("读取 {} 的 storage-state.json 失败", dir.display()))?;
    let creds = AiStudioCreds {
        email: if account.label.trim().is_empty() { dir_email } else { account.label },
        locale: account.locale,
        timezone: account.timezone,
        auth_user: account.auth_user,
        storage_state: storage,
        tier: String::new(),
    };
    save_creds(card_id, &creds)?;
    let _ = std::fs::remove_dir_all(&temp);
    Ok(creds)
}

/// 允许直接粘贴 DevTools 的「Copy as cURL」：从中取出 Cookie 请求头再交给 sidecar。
fn normalize_cookie_input(raw: &str) -> String {
    let text = raw.trim();
    if !text.to_ascii_lowercase().starts_with("curl ") {
        return text.to_string();
    }
    // DevTools 的「Copy as cURL (cmd)」用 ^" 转义引号；Cookie 值里不含引号，直接取到下一个 ^"。
    if let Some(cookie) = cmd_curl_arg(text, "-b").or_else(|| cmd_curl_arg(text, "--cookie")) {
        return format!("Cookie: {cookie}");
    }
    if let Some(cookie) = cmd_curl_header(text, "cookie") {
        return format!("Cookie:{cookie}");
    }
    if let Some(cookie) = curl_header(text, "cookie") {
        return format!("Cookie:{cookie}");
    }
    if let Some(cookie) = curl_arg(text, "-b").or_else(|| curl_arg(text, "--cookie")) {
        return format!("Cookie: {cookie}");
    }
    text.to_string()
}

fn cmd_curl_arg(text: &str, flag: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let marker = format!("{flag} ");
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&marker) {
        let start = from + pos + marker.len();
        let rest = text[start..].trim_start();
        if let Some(rest) = rest.strip_prefix("^\"")
            && let Some(end) = rest.find("^\"")
            && rest[..end].contains('=')
        {
            return Some(rest[..end].to_string());
        }
        from = start;
    }
    None
}

fn cmd_curl_header(text: &str, name: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for marker in ["-h ^\"", "--header ^\""] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(marker) {
            let start = from + pos + marker.len();
            let rest = &text[start..];
            let Some(end) = rest.find("^\"") else { break };
            let header = &rest[..end];
            if header.get(..name.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                && header.as_bytes().get(name.len()) == Some(&b':')
            {
                return Some(header[name.len() + 1..].trim().to_string());
            }
            from = start;
        }
    }
    None
}

fn curl_header(text: &str, name: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for marker in ["-h ", "--header "] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(marker) {
            let start = from + pos + marker.len();
            let (value, consumed) = quoted(text[start..].trim_start())?;
            if value.get(..name.len()).is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                && value.as_bytes().get(name.len()) == Some(&b':')
            {
                return Some(value[name.len() + 1..].trim().to_string());
            }
            from = start + consumed;
        }
    }
    None
}

fn curl_arg(text: &str, flag: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let marker = format!("{flag} ");
    let mut from = 0;
    while let Some(pos) = lower[from..].find(&marker) {
        let start = from + pos + marker.len();
        let (value, consumed) = quoted(text[start..].trim_start())?;
        if value.contains('=') {
            return Some(value.to_string());
        }
        from = start + consumed;
    }
    None
}

fn quoted(text: &str) -> Option<(String, usize)> {
    let mut chars = text.char_indices();
    let (_, quote) = chars.next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let rest = &text[quote.len_utf8()..];
    let end = rest.find(quote)?;
    Some((rest[..end].to_string(), quote.len_utf8() + end + quote.len_utf8()))
}

fn read_account_dirs(auth: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(auth).with_context(|| format!("读取 {} 失败", auth.display()))? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        if !dir.join("storage-state.json").is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        out.push((name, dir));
    }
    Ok(out)
}

/// 拉模型：临时起一个 sidecar，读它的模型目录与套餐，再停掉。
pub fn fetch_models(card_id: &str, global: &core::Global) -> Result<Vec<core::CardModel>> {
    let mut creds = load_creds(card_id)?.with_context(|| format!("AI Studio 卡 {card_id} 还没有导入 Cookie"))?;
    let sidecar = AiStudioSidecar::start(card_id, &creds, global)?;
    let client = local_client()?;
    let models = match client.get(format!("http://127.0.0.1:{}/api/models", sidecar.port)).header("Authorization", format!("Bearer {}", sidecar.key)).send() {
        Ok(resp) => {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            if !status.is_success() {
                bail!("sidecar 读取模型目录失败（HTTP {}）：{}", status.as_u16(), tail(&text, 500));
            }
            serde_json::from_str::<Value>(&text).ok().and_then(|v| v.get("models").and_then(Value::as_array).cloned()).unwrap_or_default()
        }
        Err(e) => bail!("连接 sidecar 失败：{e}"),
    };
    if let Ok(resp) = client.get(format!("http://127.0.0.1:{}/api/accounts", sidecar.port)).header("Authorization", format!("Bearer {}", sidecar.key)).send()
        && let Ok(text) = resp.text()
        && let Ok(v) = serde_json::from_str::<Value>(&text)
    {
        if let Some(account) = v.get("accounts").and_then(Value::as_array).and_then(|a| a.first()) {
            if let Some(tier) = account.get("benefit_tier").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                creds.tier = tier.to_string();
            }
            let state = account.get("state").and_then(Value::as_str).unwrap_or_default();
            if state == "auth_required" || state == "restricted" {
                let message = account.get("message").and_then(Value::as_str).unwrap_or("账户不可用");
                drop(sidecar);
                save_creds(card_id, &creds)?;
                bail!("AI Studio 账户不可用（{state}）：{message}");
            }
        }
    }
    let mut out: Vec<core::CardModel> = Vec::new();
    for model in models {
        let id = model.get("id").and_then(Value::as_str).unwrap_or_default().trim_start_matches("models/").to_string();
        if id.is_empty() {
            continue;
        }
        // Build/Applet 通道是社区封禁最集中的入口，模型清单里直接排除。
        if id.ends_with("-build") {
            continue;
        }
        if model.get("unavailable").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
            continue;
        }
        if let Some(chat) = model
            .get("capabilities")
            .and_then(Value::as_object)
            .and_then(|c| c.get("chat_model"))
            .and_then(Value::as_bool)
            && !chat
        {
            continue;
        }
        let methods = model.get("methods").and_then(Value::as_array).cloned().unwrap_or_default();
        if !methods.iter().any(|m| m.as_str() == Some("generateContent")) {
            continue;
        }
        let context = model.get("input_token_limit").and_then(Value::as_u64).filter(|&n| n > 0).unwrap_or(core::DEFAULT_CONTEXT);
        if !out.iter().any(|m| m.id == id) {
            out.push(core::CardModel { id, context });
        }
    }
    drop(sidecar);
    save_creds(card_id, &creds)?;
    Ok(out)
}

/// 网关的 AI Studio 路由：懒启动 sidecar，请求走它的 Anthropic `/v1/messages`。
pub struct AiStudioRoute {
    pub card_id: String,
    pub global: core::Global,
    pub creds: Mutex<AiStudioCreds>,
    pub sidecar: tokio::sync::Mutex<Option<Arc<AiStudioSidecar>>>,
}

impl AiStudioRoute {
    pub fn new(card_id: String, creds: AiStudioCreds, global: core::Global) -> Arc<Self> {
        Arc::new(Self { card_id, global, creds: Mutex::new(creds), sidecar: tokio::sync::Mutex::new(None) })
    }

    pub async fn ensure(&self) -> Result<Arc<AiStudioSidecar>> {
        let mut guard = self.sidecar.lock().await;
        if let Some(sidecar) = guard.as_ref() {
            return Ok(sidecar.clone());
        }
        let card_id = self.card_id.clone();
        let creds = self.creds.lock().unwrap().clone();
        let global = self.global.clone();
        let sidecar = tokio::task::spawn_blocking(move || AiStudioSidecar::start(&card_id, &creds, &global)).await.context("启动 AI Studio sidecar 任务失败")??;
        let sidecar = Arc::new(sidecar);
        *guard = Some(sidecar.clone());
        Ok(sidecar)
    }
}

/// 一个正在运行的 AIStudio2API CLI 进程。
pub struct AiStudioSidecar {
    child: Child,
    port: u16,
    key: String,
    email: String,
    card_id: String,
    temp: PathBuf,
    job: Option<JobHandle>,
    logs: Arc<Mutex<VecDeque<String>>>,
    sync_stop: Arc<std::sync::atomic::AtomicBool>,
    sync_thread: Option<std::thread::JoinHandle<()>>,
}

impl AiStudioSidecar {
    pub fn start(card_id: &str, creds: &AiStudioCreds, global: &core::Global) -> Result<Self> {
        if creds.email.trim().is_empty() {
            bail!("AI Studio 账户缺少邮箱");
        }
        if creds.storage_state.trim().is_empty() {
            bail!("AI Studio 账户缺少 storage state");
        }
        let exe = find_sidecar().context("找不到 aistudio2api.exe，先运行 bun run build:aistudio-sidecar")?;
        let temp = temp_dir("run");
        let auth = temp.join("auth");
        let account_dir = auth.join(&creds.email);
        std::fs::create_dir_all(&account_dir)?;
        let account = json!({
            "label": creds.email,
            "enabled": true,
            "proxy": "",
            "locale": creds.locale,
            "timezone": creds.timezone,
            "auth_user": creds.auth_user,
        });
        std::fs::write(account_dir.join("account.json"), serde_json::to_vec_pretty(&account)?)?;
        std::fs::write(account_dir.join("storage-state.json"), &creds.storage_state)?;

        let port = free_port()?;
        let preview = free_port()?;
        let key = format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple());
        let mut cmd = Command::new(&exe);
        cmd.current_dir(&temp)
            .arg("-open-ui=false")
            .env("LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .env("PREVIEW_LISTEN_ADDR", format!("127.0.0.1:{preview}"))
            .env("AISTUDIO_AUTH_STATES", &auth)
            .env("PROXY_API_KEY", &key)
            .env("AUTO_START", "false")
            .env("LOG_FILE", "false")
            .env("WAA_BACKEND", "spidermonkey")
            .env("HIDE_DOCK_ICON", "true")
            .env("ADMIN_AUTH_ENABLED", "false")
            .env("REQUEST_BODY_LOG", "false")
            // 只走 Playground；Build/Applet 通道风险最高，显式关闭。
            .env("UPSTREAM_CHANNELS", "playground")
            .env("BUILD_CHAT_MODELS", "false")
            // 单卡单账号，出错不换号重试；并发降到 1，宁可排队也不给上游突发。
            .env("MAX_ACCOUNT_SWITCHES", "0")
            .env("PER_ACCOUNT_CONCURRENCY", "1")
            .env("MAX_ACTIVE_WORKERS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        apply_proxy_env(&mut cmd, global, false);
        hide_window(&mut cmd);
        let mut child = cmd.spawn().with_context(|| format!("启动 {} 失败", exe.display()))?;
        let job = assign_job(child.id());
        let logs = Arc::new(Mutex::new(VecDeque::new()));
        if let Some(stdout) = child.stdout.take() {
            collect_logs(stdout, logs.clone());
        }
        if let Some(stderr) = child.stderr.take() {
            collect_logs(stderr, logs.clone());
        }

        let sync_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sync_thread = Some(spawn_cookie_sync(card_id, &account_dir, sync_stop.clone()));
        let sidecar = Self {
            child,
            port,
            key,
            email: creds.email.clone(),
            card_id: card_id.to_string(),
            temp,
            job,
            logs,
            sync_stop,
            sync_thread,
        };
        if let Err(first) = sidecar.wait_ready() {
            let text = first.to_string();
            // 上游偶发 EOF / CORS 预检失败时重启一次生成服务；账户本身不可用就不浪费时间重试。
            if text.contains("账户不可用") || text.contains("没有加载到账户") {
                return Err(first);
            }
            if let Ok(client) = local_client() {
                let _ = client
                    .post(format!("http://127.0.0.1:{}/api/control/restart", sidecar.port))
                    .timeout(Duration::from_secs(10))
                    .send();
            }
            sidecar.wait_ready().with_context(|| format!("重试后仍失败（第一次：{text}）"))?;
        }
        Ok(sidecar)
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    fn wait_ready(&self) -> Result<()> {
        let client = local_client()?;
        let health = format!("http://127.0.0.1:{}/health", self.port);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(20) {
            if let Ok(resp) = client.get(&health).send()
                && resp.status().is_success()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let start_url = format!("http://127.0.0.1:{}/api/control/start", self.port);
        if let Ok(resp) = client.post(&start_url).body("").send() {
            let status = resp.status();
            let text = resp.text().unwrap_or_default();
            if !status.is_success() {
                bail!("sidecar 启动生成服务失败（HTTP {}）：{}", status.as_u16(), tail(&text, 800));
            }
            if let Ok(v) = serde_json::from_str::<Value>(&text)
                && let Some(message) = v.pointer("/error/message").and_then(Value::as_str)
            {
                bail!("sidecar 启动生成服务失败：{message}");
            }
        }
        let status_url = format!("http://127.0.0.1:{}/api/status", self.port);
        let models_url = format!("http://127.0.0.1:{}/api/models", self.port);
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut last = String::new();
        let mut stopped = 0u32;
        while Instant::now() < deadline {
            if let Ok(resp) = client.get(&status_url).send()
                && let Ok(text) = resp.text()
                && let Ok(v) = serde_json::from_str::<Value>(&text)
            {
                let state = v.get("state").and_then(Value::as_str).unwrap_or_default();
                let ready = v.get("ready").and_then(Value::as_bool).unwrap_or(false);
                let total = v.pointer("/accounts/total").and_then(Value::as_u64).unwrap_or(0);
                let auth_required = v.pointer("/accounts/auth_required").and_then(Value::as_u64).unwrap_or(0);
                last = format!("state={state} ready={ready} total={total} auth_required={auth_required}");
                if total == 0 {
                    self.fail("sidecar 没有加载到账户，检查 Cookie 与邮箱是否有效")?;
                }
                if auth_required > 0 {
                    let message = self.account_message(&client).unwrap_or_else(|| "账户需要重新登录".into());
                    self.fail(&format!("AI Studio 账户不可用：{message}"))?;
                }
                if state == "STOPPED" && !ready {
                    stopped += 1;
                    if stopped >= 30 {
                        let message = self.account_message(&client).unwrap_or_default();
                        self.fail(&format!("sidecar 生成服务启动失败{message}"))?;
                    }
                } else {
                    stopped = 0;
                }
                if ready {
                    if let Ok(models) = client.get(&models_url).header("Authorization", format!("Bearer {}", self.key)).send()
                        && let Ok(text) = models.text()
                        && let Ok(v) = serde_json::from_str::<Value>(&text)
                        && v.get("models").and_then(Value::as_array).is_some_and(|m| !m.is_empty())
                    {
                        return Ok(());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        self.fail(&format!("等待 sidecar 就绪超时（{last}）"))
    }

    fn account_message(&self, client: &reqwest::blocking::Client) -> Option<String> {
        let url = format!("http://127.0.0.1:{}/api/accounts", self.port);
        let text = client.get(url).header("Authorization", format!("Bearer {}", self.key)).send().ok()?.text().ok()?;
        let v: Value = serde_json::from_str(&text).ok()?;
        let account = v.get("accounts")?.as_array()?.first()?;
        let state = account.get("state").and_then(Value::as_str).unwrap_or_default();
        let message = account.get("message").and_then(Value::as_str).unwrap_or_default();
        let catalog = account.get("catalog_error").and_then(Value::as_str).unwrap_or_default();
        Some(format!("{state} {message} {catalog}").trim().to_string())
    }

    fn fail<T>(&self, message: &str) -> Result<T> {
        let logs = self.logs.lock().unwrap();
        let tail: Vec<String> = logs.iter().rev().take(12).cloned().collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        if tail.is_empty() {
            bail!("{message}");
        }
        bail!("{message}\n{tail}")
    }
}

impl Drop for AiStudioSidecar {
    fn drop(&mut self) {
        if let Ok(client) = local_client() {
            let _ = client
                .post(format!("http://127.0.0.1:{}/api/control/stop", self.port))
                .header("Authorization", format!("Bearer {}", self.key))
                .timeout(Duration::from_secs(2))
                .send();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.sync_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.sync_thread.take() {
            let _ = handle.join();
        }
        // 把 sidecar 更新过的 Cookie 写回凭据管理器；写失败不影响退出。
        sync_cookie_once(&self.card_id, &self.temp.join("auth").join(&self.email));
        let _ = std::fs::remove_dir_all(&self.temp);
        drop(self.job.take());
    }
}

/// 每 30 秒把 sidecar 更新过的 storage-state 写回凭据管理器；进程被强制结束时最多丢 30 秒的轮换。
fn spawn_cookie_sync(card_id: &str, account_dir: &Path, stop: Arc<std::sync::atomic::AtomicBool>) -> std::thread::JoinHandle<()> {
    let card_id = card_id.to_string();
    let account_dir = account_dir.to_path_buf();
    std::thread::spawn(move || {
        while !stop.load(std::sync::atomic::Ordering::Relaxed) {
            for _ in 0..30 {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            sync_cookie_once(&card_id, &account_dir);
        }
    })
}

fn sync_cookie_once(card_id: &str, account_dir: &Path) {
    let storage = std::fs::read_to_string(account_dir.join("storage-state.json")).unwrap_or_default();
    if storage.trim().is_empty() {
        return;
    }
    if let Ok(Some(mut creds)) = crate::oauth::load_creds_json::<AiStudioCreds>(card_id) {
        if creds.storage_state != storage {
            creds.storage_state = storage;
            let _ = save_creds(card_id, &creds);
        }
    }
}

fn local_client() -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .context("创建本机 HTTP 客户端失败")
}

fn temp_dir(kind: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clade-aistudio-{kind}-{}", uuid::Uuid::new_v4().simple()));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).context("选择空闲端口失败")?;
    Ok(listener.local_addr()?.port())
}

fn tail(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        text.to_string()
    } else {
        chars[chars.len() - limit..].iter().collect()
    }
}

fn collect_logs<R: std::io::Read + Send + 'static>(reader: R, logs: Arc<Mutex<VecDeque<String>>>) {
    std::thread::spawn(move || {
        let reader = BufReader::new(reader);
        for line in reader.lines().map_while(|l| l.ok()) {
            let mut logs = logs.lock().unwrap();
            if logs.len() >= 40 {
                logs.pop_front();
            }
            logs.push_back(line);
        }
    });
}

fn hide_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW：不要把 sidecar 的控制台窗口弹出来
        cmd.creation_flags(0x0800_0000);
    }
}

/// 把 clade 的代理策略映射到 sidecar 的 `PROXY` 环境变量；`for_setup` 时用 `--proxy` 参数。
fn apply_proxy_env(cmd: &mut Command, global: &core::Global, for_setup: bool) {
    match core::resolve_proxy(global) {
        gateway::Proxy::Set { http, .. } => {
            if for_setup {
                cmd.arg("--proxy").arg(http);
            } else {
                cmd.env("PROXY", http);
            }
        }
        gateway::Proxy::Off => {
            cmd.env("NO_PROXY", "*").env("no_proxy", "*");
        }
        gateway::Proxy::Env | gateway::Proxy::System => {}
    }
}

/// 按优先级查找 aistudio2api.exe。
pub fn find_sidecar() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("CLADE_AISTUDIO_SIDECAR") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let candidates = [
        dir.join("aistudio2api.exe"),
        dir.join("resources").join("aistudio2api.exe"),
        dir.join("..").join("..").join("resources").join("aistudio2api.exe"),
        dir.join("..").join("..").join("..").join("resources").join("aistudio2api.exe"),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

// ---------- Windows Job Object：clade 退出时一并结束 sidecar ----------

struct JobHandle(windows_sys::Win32::Foundation::HANDLE);

// HANDLE 是进程内的内核对象句柄，JobHandle 只在创建它的进程内使用。
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl Drop for JobHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cookie_input_extracts_curl_header() {
        let curl = "curl 'https://aistudio.google.com/' -H 'User-Agent: x' -H 'Cookie: SAPISID=a; __Secure-1PSID=b'";
        assert_eq!(normalize_cookie_input(curl), "Cookie:SAPISID=a; __Secure-1PSID=b");
        assert_eq!(normalize_cookie_input("SAPISID=a; __Secure-1PSID=b"), "SAPISID=a; __Secure-1PSID=b");
    }

    #[test]
    fn normalize_cookie_input_extracts_curl_cookie_flag() {
        let curl = "curl --cookie 'SAPISID=a; __Secure-1PSID=b' https://aistudio.google.com/";
        assert_eq!(normalize_cookie_input(curl), "Cookie: SAPISID=a; __Secure-1PSID=b");
    }

    #[test]
    fn normalize_cookie_input_extracts_cmd_curl_cookie() {
        let curl = "curl --url ^\"https://aistudio.google.com/^\" ^\n  -b ^\"SAPISID=a; __Secure-1PSID=b^\"";
        assert_eq!(normalize_cookie_input(curl), "Cookie: SAPISID=a; __Secure-1PSID=b");
    }

    #[test]
    #[ignore]
    fn cleanup_test_creds() {
        let _ = crate::oauth::delete_creds("ai-gateway-test");
        let _ = crate::oauth::delete_creds("aistudio-test");
    }

    /// 真实本机 Chrome Profile 列表。
    #[test]
    #[ignore]
    fn chrome_profiles_real() {
        let list = chrome_profiles(&core::Global::default()).expect("列出 Chrome Profile");
        println!("{list:?}");
    }

    /// 真实 Chrome 导入 + 用导入后的凭据启动 sidecar 生成：需要 AISTUDIO_TEST_CHROME_ID / AISTUDIO_TEST_CHROME_EMAIL。
    #[test]
    #[ignore]
    fn import_chrome_real_and_generate() {
        let profile = std::env::var("AISTUDIO_TEST_CHROME_ID").expect("AISTUDIO_TEST_CHROME_ID");
        let email = std::env::var("AISTUDIO_TEST_CHROME_EMAIL").expect("AISTUDIO_TEST_CHROME_EMAIL");
        let creds = import_chrome("chrome-test", &profile, &email, &core::Global::default()).expect("导入 Chrome 账户");
        println!("email={} auth_user={} tier={} storage_len={}", creds.email, creds.auth_user, creds.tier, creds.storage_state.len());
        assert_eq!(creds.email, email);
        let state: Value = serde_json::from_str(&creds.storage_state).expect("storage state JSON");
        assert!(state.get("aistudio2api").is_some(), "缺少 OAuth/DBSC 认证扩展");
        let sidecar = AiStudioSidecar::start(
            "chrome-test",
            &creds,
            &core::Global { proxy: Some(core::Switch::Off), ..Default::default() },
        )
        .expect("启动 sidecar");
        let client = local_client().unwrap();
        let resp = client
            .post(format!("http://127.0.0.1:{}/v1/messages", sidecar.port()))
            .bearer_auth(sidecar.key())
            .json(&json!({
                "model": "gemini-3.6-flash",
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "Reply with exactly OK"}],
                "stream": false
            }))
            .timeout(Duration::from_secs(180))
            .send()
            .expect("请求 sidecar");
        let status = resp.status();
        let text = resp.text().unwrap();
        assert!(status.is_success(), "{status}: {text}");
        assert!(text.contains("\"type\":\"message\""), "{text}");
        drop(sidecar);
        let _ = crate::oauth::delete_creds("chrome-test");
    }

    /// 真实 Cookie 扫描：需要 AISTUDIO_TEST_CURL。
    #[test]
    #[ignore]
    fn discover_real_curl() {
        let source = std::env::var("AISTUDIO_TEST_CURL").expect("AISTUDIO_TEST_CURL");
        let list = discover_cookies(&source, &core::Global::default()).expect("扫描 Cookie");
        println!("{list:?}");
        assert!(list.iter().any(|c| c.email == "xd.xanerix@gmail.com"), "{list:?}");
    }

    /// 真实 Cookie 导入：需要 AISTUDIO_TEST_CURL 指向 DevTools「Copy as cURL」文件。
    #[test]
    #[ignore]
    fn import_real_curl() {
        let source = std::env::var("AISTUDIO_TEST_CURL").expect("AISTUDIO_TEST_CURL");
        let creds = import_cookies("aistudio-test", &source, None, 1, &core::Global::default()).expect("导入 Cookie");
        assert_eq!(creds.email, "xd.xanerix@gmail.com");
        assert_eq!(creds.auth_user, 1);
        assert!(!creds.storage_state.is_empty());
        assert!(creds.tier.is_empty());
        let _ = crate::oauth::delete_creds("aistudio-test");
    }

    /// 经 clade 网关到 sidecar 的真实请求：需要 AISTUDIO_TEST_CURL。
    #[test]
    #[ignore]
    fn gateway_real_generation() {
        let source = std::env::var("AISTUDIO_TEST_CURL").expect("AISTUDIO_TEST_CURL");
        let creds = import_cookies("ai-gateway-test", &source, None, 1, &core::Global::default()).expect("导入 Cookie");
        let route = AiStudioRoute::new("ai-gateway-test".into(), creds, core::Global { proxy: Some(core::Switch::Off), ..Default::default() });
        let card = core::Card {
            id: "ai-gateway-test".into(),
            name: "AI Studio 测试".into(),
            kind: core::CardKind::AiStudio,
            model_list: vec![core::CardModel { id: "gemini-3.6-flash".into(), context: core::DEFAULT_CONTEXT }],
            ..Default::default()
        };
        let token = "gateway-test-token".to_string();
        let port = crate::gateway::start(crate::gateway::Config {
            routes: vec![crate::gateway::Route {
                card,
                auth: crate::gateway::RouteAuth::AiStudio(route),
                protocol: core::ApiFormat::Anthropic,
            }],
            token: token.clone(),
            log: None,
            proxy: crate::gateway::Proxy::Off,
            classifier_prompt: None,
            web_search_model: None,
            compact_model: None,
            usage: None,
            agy_sidecar: false,
        })
        .expect("启动网关");
        let client = reqwest::blocking::Client::builder().no_proxy().timeout(Duration::from_secs(240)).build().unwrap();
        let resp = client
            .post(format!("http://127.0.0.1:{port}/v1/messages"))
            .header("x-api-key", &token)
            .json(&json!({
                "model": "cl-claude-ai-gateway-test--gemini-3.6-flash",
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "Reply with exactly OK"}]
            }))
            .send()
            .expect("请求网关");
        let status = resp.status();
        let text = resp.text().unwrap();
        assert!(status.is_success(), "{status}: {text}");
        assert!(text.contains("\"type\":\"message\""), "{text}");
        assert!(text.contains("OK"), "{text}");
    }

    /// 真实账号的 sidecar 冒烟测试：需要 AISTUDIO_TEST_AUTH（含 <邮箱>/ 的 auth 目录）与 AISTUDIO_TEST_EMAIL。
    #[test]
    #[ignore]
    fn sidecar_real_generation() {
        let auth = std::env::var("AISTUDIO_TEST_AUTH").expect("AISTUDIO_TEST_AUTH");
        let email = std::env::var("AISTUDIO_TEST_EMAIL").expect("AISTUDIO_TEST_EMAIL");
        let dir = Path::new(&auth).join(&email);
        let account: AccountFile = serde_json::from_str(&std::fs::read_to_string(dir.join("account.json")).unwrap()).unwrap();
        let creds = AiStudioCreds {
            email,
            locale: account.locale,
            timezone: account.timezone,
            auth_user: account.auth_user,
            storage_state: std::fs::read_to_string(dir.join("storage-state.json")).unwrap(),
            tier: String::new(),
        };
        let global = core::Global { proxy: Some(core::Switch::Off), ..Default::default() };
        let sidecar = AiStudioSidecar::start("aistudio-test", &creds, &global).expect("启动 sidecar");
        let client = local_client().unwrap();
        let resp = client
            .post(format!("http://127.0.0.1:{}/v1/messages", sidecar.port()))
            .bearer_auth(sidecar.key())
            .json(&json!({
                "model": "gemini-3.6-flash",
                "max_tokens": 128,
                "messages": [{"role": "user", "content": "Reply with exactly OK"}],
                "stream": false
            }))
            .timeout(Duration::from_secs(180))
            .send()
            .expect("请求 sidecar");
        let status = resp.status();
        let text = resp.text().unwrap();
        assert!(status.is_success(), "{status}: {text}");
        assert!(text.contains("\"type\":\"message\""), "{text}");
        drop(sidecar);
        let _ = crate::oauth::delete_creds("aistudio-test");
    }
}

fn assign_job(pid: u32) -> Option<JobHandle> {
    use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return None;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        );
        if ok == 0 {
            CloseHandle(job);
            return None;
        }
        let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, FALSE, pid);
        if process.is_null() {
            CloseHandle(job);
            return None;
        }
        let assigned = AssignProcessToJobObject(job, process);
        CloseHandle(process);
        if assigned == 0 {
            CloseHandle(job);
            return None;
        }
        Some(JobHandle(job))
    }
}
