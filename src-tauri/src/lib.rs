pub mod agy_sidecar;
pub mod aistudio;
pub mod aistudio_wire;
pub mod antigravity;
pub mod antigravity_sim;
pub mod cli;
pub mod convert;
pub mod core;
pub mod gateway;
pub mod monitor;
pub mod oauth;
pub mod openai_oauth;
pub mod openai_siwc;
pub mod rate_limit;
pub mod usage_store;

use core::{ApiFormat, Auth, AuthStatus, Card, CardKind, DirCheck, Global, GlobalPolicyState, Library, Profile, Switch, SwitchDef, Usage};
use monitor::{LiveGatewaySession, MonitorManager, MonitorPush, MonitorSnapshot};
use openai_oauth::DeviceFlowStart;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};
use tauri::Emitter;

type Res<T> = Result<T, String>;

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// 控制台启动器 clade.exe 与 GUI 放在同一目录
fn exe_dir() -> PathBuf {
    std::env::current_exe().unwrap().parent().unwrap().to_path_buf()
}

fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SwitchDefs {
    global: &'static [SwitchDef],
    profile: &'static [SwitchDef],
    compat: &'static [SwitchDef],
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct State {
    root: String,
    global: Global,
    cards: Vec<Card>,
    profiles: Vec<Profile>,
    library: Library,
    /// 模型卡 id -> 是否已存 key
    has_key: BTreeMap<String, bool>,
    /// 环境里存在、启动时会被清除的冲突变量名
    conflict_env: Vec<&'static str>,
    switches: SwitchDefs,
    /// Windows 当前生效的系统代理状态（静态代理 / PAC / WPAD），未启用时为 None
    system_proxy: Option<String>,
    /// 推荐的精简 auto 模式分类器提示词模板
    default_classifier_prompt: &'static str,
    /// 从 ~/.claude/settings.json 读出的权限与署名当前状态
    global_policy: GlobalPolicyState,
    /// 检测到的 Claude Code CLI 路径（None 表示未安装或不在 PATH 中）
    claude_path: Option<String>,
    /// 本机是否可用 winget（用于安装引导）
    has_winget: bool,
}

#[tauri::command]
fn get_state() -> Res<State> {
    let store = core::load().map_err(err)?;
    let mut has_key = BTreeMap::new();
    for c in &store.cards {
        has_key.insert(c.id.clone(), core::get_key(&c.id).map_err(err)?.is_some());
    }
    Ok(State {
        root: core::root().display().to_string(),
        library: core::library().map_err(err)?,
        global: store.global,
        cards: store.cards,
        profiles: store.profiles,
        has_key,
        conflict_env: core::conflict_env(),
        switches: SwitchDefs {
            global: core::GLOBAL_SWITCHES,
            profile: core::PROFILE_SWITCHES,
            compat: core::COMPAT_SWITCHES,
        },
        system_proxy: core::system_proxy(),
        default_classifier_prompt: core::DEFAULT_CLASSIFIER_PROMPT,
        global_policy: core::global_policy_state(),
        claude_path: core::find_claude().map(|p| p.display().to_string()),
        has_winget: core::has_winget(),
    })
}

#[tauri::command]
fn save_global(mut global: Global) -> Res<()> {
    global.proxy_url = core::parse_custom_proxy_url(&global.proxy_url).map_err(err)?;
    core::validate_global(&global).map_err(err)?;
    let mut store = core::load().map_err(err)?;
    store.global = global;
    core::save(&store).map_err(err)
}

/// key: None 不改，Some("") 删除，其余为新值
#[tauri::command]
async fn save_card(mut card: Card, key: Option<String>, is_new: bool) -> Res<()> {
    tauri::async_runtime::spawn_blocking(move || -> Res<()> {
        if card.kind != CardKind::Api {
            card.client_header_preset = None;
        }
        card.codex_fast_models.retain(|id| {
            card.kind == CardKind::OpenAiOAuth && card.model_list.iter().any(|m| &m.id == id)
        });
        if card.kind == CardKind::Official {
            card.rate_limit = None;
            for m in &mut card.model_list {
                m.rate_limit = None;
            }
        } else {
            card.rate_limit = card.rate_limit.and_then(|r| r.normalized());
            for m in &mut card.model_list {
                m.rate_limit = m.rate_limit.take().and_then(|r| r.normalized());
            }
        }
        core::validate_card(&card).map_err(err)?;
        let mut store = core::load().map_err(err)?;
        let pos = store.cards.iter().position(|c| c.id == card.id);
        match (pos, is_new) {
            (Some(_), true) => return Err(format!("模型卡 {} 已存在", card.id)),
            (None, false) => return Err(format!("模型卡 {} 不存在", card.id)),
            _ => {}
        }
        if let Some(k) = key {
            core::set_key(&card.id, k.trim()).map_err(err)?;
        }
        let rate_limit_changed = pos.is_some_and(|i| {
            gateway::RateLimitUpdate::from_card(&store.cards[i]) != gateway::RateLimitUpdate::from_card(&card)
        });
        let saved = if rate_limit_changed { Some(card.clone()) } else { None };
        match pos {
            Some(i) => store.cards[i] = card,
            None => store.cards.push(card),
        }
        core::save(&store).map_err(err)?;
        if let Some(updated) = saved {
            gateway::notify_rate_limit_update(&updated);
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn delete_card(id: String) -> Res<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut store = core::load()?;
        core::delete_card(&mut store, &id)?;
        core::save(&store)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

/// key 为空时用 card_id 已保存的 key；OpenAI / Antigravity 登录卡走各自订阅模型接口。
#[tauri::command]
async fn fetch_models(
    base_url: String, protocol: ApiFormat, auth: Auth, key: String, card_id: String,
    client_header_preset: Option<core::ClientHeaderPreset>,
) -> Res<core::ModelCatalog> {
    let store = core::load().map_err(err)?;
    if let Some(c) = store.cards.iter().find(|c| c.id == card_id) {
        match c.kind {
            CardKind::OpenAiOAuth => return openai_oauth::fetch_model_catalog(&card_id, &store.global).await.map_err(err),
            CardKind::OpenAiSiwc => return openai_siwc::fetch_models(&card_id, &store.global).await.map(Into::into).map_err(err),
            CardKind::Antigravity => return antigravity::fetch_models(&card_id, &store.global).await.map(Into::into).map_err(err),
            CardKind::AiStudio => return Err("AI Studio 卡请使用 aistudio_fetch_models".into()),
            _ => {}
        }
    }
    let key = if key.trim().is_empty() {
        core::get_key(&card_id).map_err(err)?.ok_or("先填 API key")?
    } else {
        key.trim().to_string()
    };
    let global = store.global;
    tauri::async_runtime::spawn_blocking(move || core::fetch_models(&base_url, protocol, auth, &key, &global, client_header_preset))
        .await
        .map_err(|e| e.to_string())?
        .map(Into::into)
        .map_err(err)
}

/// AI Studio 卡：查询本机油猴 Bridge 运行状态与在线浏览器标签页列表。
#[tauri::command]
async fn aistudio_bridge_status() -> Res<crate::aistudio::BridgeStatus> {
    tauri::async_runtime::spawn_blocking(crate::aistudio::bridge_status)
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

/// AI Studio 卡：生成内置本机端口与随机令牌的油猴脚本全文。
#[tauri::command]
fn aistudio_userscript() -> Res<String> {
    crate::aistudio::render_userscript().map_err(err)
}

/// AI Studio 卡：将指定在线浏览器账号（邮箱 + authuser + 套餐）绑定到当前模型卡。
#[tauri::command]
async fn aistudio_bind_account(id: String, email: String, auth_user: Option<u8>, tier: Option<String>) -> Res<AuthStatus> {
    core::validate_name(&id).map_err(err)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::aistudio::bind_account(&id, &email, auth_user.unwrap_or(0), tier.as_deref().unwrap_or(""))?;
        crate::aistudio::auth_status(&id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

/// AI Studio 卡：经本机油猴桥接拉取 Playground 可用聊天模型列表。
#[tauri::command]
async fn aistudio_fetch_models(id: String) -> Res<Vec<core::CardModel>> {
    tauri::async_runtime::spawn_blocking(move || crate::aistudio::fetch_models(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

#[tauri::command]
async fn card_status(id: String) -> Res<AuthStatus> {
    tauri::async_runtime::spawn_blocking(move || core::card_auth_status(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

#[tauri::command]
async fn card_logout(id: String) -> Res<()> {
    tauri::async_runtime::spawn_blocking(move || core::card_logout(&id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

/// card 为空时查 ~/.claude 的登录
#[tauri::command]
async fn usage(card: String) -> Res<Usage> {
    tauri::async_runtime::spawn_blocking(move || core::usage(&card))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)
}

/// 新开一个 pwsh7 窗口，在官方卡目录里运行 claude auth login --claudeai（要在浏览器里完成授权）。
/// 成功就自动关窗口，失败停住让用户看报错；等窗口关掉后返回最新的登录状态。
#[tauri::command]
async fn card_login(id: String) -> Res<AuthStatus> {
    core::validate_name(&id).map_err(err)?;
    let pwsh = core::find_pwsh().ok_or("找不到 pwsh7")?;
    let claude = core::find_claude().ok_or("未检测到 Claude Code CLI（claude），请先安装 Claude Code")?;
    let dir = core::card_dir(&id);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let d = ps_quote(&dir.to_string_lossy());
    let claude_q = ps_quote(&claude.to_string_lossy());
    let mut clear: Vec<String> = core::CONFLICT_ENV.iter().map(|k| format!("Remove-Item Env:{k} -ErrorAction Ignore")).collect();
    // 代理开关和 core::apply_proxy 一样处理；pwsh 配置文件里设的代理变量在这之前已经生效
    let global = core::load().map_err(err)?.global;
    match global.proxy {
        Some(Switch::Off) => clear.extend(core::PROXY_ENV.map(|k| format!("Remove-Item Env:{k} -ErrorAction Ignore"))),
        None | Some(Switch::On) => {
            if let Some(p) = core::child_proxy_fallback(&global, core::DEFAULT_PROXY_PROBE_URL) {
                let p = ps_quote(&p);
                clear.extend(core::PROXY_ENV.map(|k| format!("if (-not $env:{k}) {{ $env:{k}={p} }}")));
            }
        }
    }
    let script = format!(
        "{}; $env:CLAUDE_CONFIG_DIR={d}; $env:CLAUDE_SECURESTORAGE_CONFIG_DIR={d}; & {claude_q} auth login --claudeai; if ($LASTEXITCODE) {{ Read-Host '登录没有成功，按回车关闭窗口' }}",
        clear.join("; ")
    );
    let cmdline = format!("\"{}\" -NoLogo -Command \"{script}\"", pwsh.display());
    tauri::async_runtime::spawn_blocking(move || {
        core::spawn_console(&cmdline, Some(&dir), true)?;
        core::card_auth_status(&id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn openai_browser_login(id: String) -> Res<AuthStatus> {
    core::validate_name(&id).map_err(err)?;
    let global = core::load().map_err(err)?.global;
    openai_oauth::browser_login(&id, &global).await.map_err(err)
}

#[tauri::command]
fn openai_cancel_login() {
    openai_oauth::cancel_browser_login();
}

#[tauri::command]
async fn openai_siwc_browser_login(
    id: String,
    fresh: Option<bool>,
    force_consent: Option<bool>,
) -> Res<AuthStatus> {
    core::validate_name(&id).map_err(err)?;
    let global = core::load().map_err(err)?.global;
    openai_siwc::browser_login(&id, &global, fresh.unwrap_or(false), force_consent.unwrap_or(false))
        .await
        .map_err(err)
}

#[tauri::command]
fn openai_siwc_cancel_login() {
    openai_siwc::cancel_browser_login();
}

#[tauri::command]
async fn openai_device_start() -> Res<DeviceFlowStart> {
    let global = core::load().map_err(err)?.global;
    openai_oauth::start_device_flow(&global).await.map_err(err)
}

#[tauri::command]
async fn openai_device_poll(id: String, device_auth_id: String, user_code: String) -> Res<Option<AuthStatus>> {
    core::validate_name(&id).map_err(err)?;
    let global = core::load().map_err(err)?.global;
    openai_oauth::poll_device_flow(&id, &device_auth_id, &user_code, &global)
        .await
        .map_err(err)
}

#[tauri::command]
async fn antigravity_browser_login(id: String) -> Res<AuthStatus> {
    core::validate_name(&id).map_err(err)?;
    let global = core::load().map_err(err)?.global;
    antigravity::browser_login(&id, &global).await.map_err(err)
}

#[tauri::command]
fn antigravity_cancel_login() {
    antigravity::cancel_browser_login();
}

#[tauri::command]
fn save_profile(profile: Profile, is_new: bool, old_name: Option<String>) -> Res<()> {
    core::validate_name(&profile.name).map_err(err)?;
    let mut store = core::load().map_err(err)?;
    if !is_new
        && let Some(old) = old_name.as_deref()
        && old != profile.name
    {
        core::validate_name(old).map_err(err)?;
        let new_name = profile.name.clone();
        let src = core::profile_dir(old);
        let dst = core::profile_dir(&new_name);
        let had_src = src.exists();
        core::rename_profile_with(&mut store, old, profile).map_err(err)?;
        if let Err(e) = core::save(&store) {
            if had_src && dst.exists() && !src.exists() {
                let _ = std::fs::rename(&dst, &src);
            }
            return Err(err(e));
        }
        let _ = usage_store::rename_profile_records(old, &new_name, &src, &dst);
        return Ok(());
    }
    let pos = store.profiles.iter().position(|p| p.name == profile.name);
    match (pos, is_new) {
        (Some(_), true) => return Err(format!("{} 已存在", profile.name)),
        (None, false) => return Err(format!("{} 不存在", profile.name)),
        _ => {}
    }
    core::apply(&store, &profile).map_err(err)?;
    match pos {
        Some(i) => store.profiles[i] = profile,
        None => store.profiles.push(profile),
    }
    core::save(&store).map_err(err)
}

#[tauri::command]
fn clone_profile(src: String, name: String) -> Res<()> {
    let mut store = core::load().map_err(err)?;
    let p = core::clone_profile(&store, &src, &name).map_err(err)?;
    core::apply(&store, &p).map_err(err)?;
    store.profiles.push(p);
    core::save(&store).map_err(err)
}

/// 只移除登记，目录保留（里面有历史记录和登录凭据）
#[tauri::command]
fn delete_profile(name: String) -> Res<()> {
    let mut store = core::load().map_err(err)?;
    store.profiles.retain(|p| p.name != name);
    core::save(&store).map_err(err)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PwshStatus {
    pwsh: Option<String>,
    winget: bool,
    claude: Option<String>,
}

#[tauri::command]
fn pwsh_status() -> PwshStatus {
    PwshStatus {
        pwsh: core::find_pwsh().map(|p| p.display().to_string()),
        winget: core::has_winget(),
        claude: core::find_claude().map(|p| p.display().to_string()),
    }
}

/// 在新控制台窗口里安装 Claude Code（method: "script" 官方脚本 / "winget"），装完返回重新检测的结果。
#[tauri::command]
async fn install_claude(method: String) -> Res<PwshStatus> {
    let cmdline = match method.as_str() {
        "winget" => {
            if !core::has_winget() {
                return Err("未检测到 winget，请改用官方脚本安装".into());
            }
            "winget install --id Anthropic.ClaudeCode".to_string()
        }
        "script" => {
            let shell = core::find_pwsh().unwrap_or_else(|| PathBuf::from("powershell.exe"));
            format!(
                "\"{}\" -NoLogo -Command \"irm https://claude.ai/install.ps1 | iex; if (-not $?) {{ Read-Host '安装遇到错误，按回车关闭窗口' }}\"",
                shell.display()
            )
        }
        _ => return Err(format!("不支持的安装方式：{method}")),
    };
    tauri::async_runtime::spawn_blocking(move || core::spawn_console(&cmdline, None, true))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)?;
    Ok(pwsh_status())
}

/// 在新控制台窗口里跑 winget 安装 pwsh7（用户能看到进度、回答协议提示），装完返回重新检测的结果。
#[tauri::command]
async fn install_pwsh() -> Res<PwshStatus> {
    tauri::async_runtime::spawn_blocking(|| core::spawn_console("winget install --id Microsoft.PowerShell", None, true))
        .await
        .map_err(|e| e.to_string())?
        .map_err(err)?;
    Ok(pwsh_status())
}

#[tauri::command]
fn recent_dirs(name: String) -> Vec<String> {
    core::recent_dirs(&name)
}

#[tauri::command]
fn check_dir(name: String, dir: String) -> Res<DirCheck> {
    core::check_dir(&name, Path::new(&dir)).map_err(err)
}

/// 新开一个 pwsh7 窗口，在 dir 里运行 clade <name>；claude 退出后窗口停在提示符。
#[tauri::command]
fn launch(name: String, dir: String) -> Res<()> {
    if core::find_claude().is_none() {
        return Err("未检测到 Claude Code CLI（claude），请先安装 Claude Code 后再启动".into());
    }
    let pwsh = core::find_pwsh().ok_or("找不到 pwsh7")?;
    // name 已通过 validate_name，只含小写字母、数字和 -
    #[cfg(debug_assertions)]
    let script = {
        let gui = std::env::current_exe().map_err(|e| e.to_string())?;
        format!("& {} --clade-cli {}", ps_quote(&gui.to_string_lossy()), name)
    };
    #[cfg(not(debug_assertions))]
    let script = {
        let clade = exe_dir().join("clade.exe");
        if !clade.exists() {
            return Err(format!("找不到 {}，请检查安装是否完整或是否被杀毒软件隔离", clade.display()));
        }
        format!("& {} {}", ps_quote(&clade.to_string_lossy()), name)
    };
    // Windows 路径里不会有双引号，直接包一层即可
    let cmdline = format!("\"{}\" -NoLogo -NoExit -Command \"{script}\"", pwsh.display());
    core::spawn_console(&cmdline, Some(Path::new(&dir)), false).map_err(err)
}

/// name 为空时打开数据目录 ~/.clade
#[tauri::command]
fn open_dir(name: String) -> Res<()> {
    let dir = if name.is_empty() { core::root() } else { core::profile_dir(&name) };
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Command::new("explorer.exe").arg(dir).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// 用默认浏览器打开网址
#[tauri::command]
fn open_url(url: String) -> Res<()> {
    Command::new("explorer.exe").arg(url).spawn().map_err(|e| e.to_string())?;
    Ok(())
}

/// 把 clade 所在目录加入用户级 PATH。返回 (目录, 是否新加入)。
#[tauri::command]
fn add_to_path() -> Res<(String, bool)> {
    let dir = exe_dir();
    let clade = dir.join("clade.exe");
    if !clade.is_file() {
        return Err(format!("未在 {} 找到 clade.exe，请检查安装是否完整或是否被杀毒软件隔离", dir.display()));
    }
    let added = core::add_to_user_path(&dir).map_err(err)?;
    Ok((dir.display().to_string(), added))
}

#[tauri::command]
fn import_claude() -> Res<Vec<String>> {
    core::import_from_claude().map_err(err)
}

// ---------- 用量记录与统计 ----------

#[tauri::command]
async fn get_usage_dashboard(filter: usage_store::UsageFilter) -> Res<usage_store::UsageDashboard> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = usage_store::open_db()?;
        usage_store::query_dashboard(&conn, &filter)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn get_usage_logs(
    filter: usage_store::UsageFilter,
    limit: u32,
    offset: u32,
) -> Res<usage_store::UsageLogsPage> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = usage_store::open_db()?;
        usage_store::query_logs(&conn, &filter, limit, offset)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn list_model_prices() -> Res<Vec<usage_store::ModelPrice>> {
    tauri::async_runtime::spawn_blocking(|| {
        let conn = usage_store::open_db()?;
        usage_store::list_model_prices(&conn)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn save_model_price(price: usage_store::ModelPrice) -> Res<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = usage_store::open_db()?;
        usage_store::save_model_price(&conn, &price)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn delete_model_price(model_id: String) -> Res<()> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = usage_store::open_db()?;
        usage_store::delete_model_price(&conn, &model_id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn export_usage_csv(filter: usage_store::UsageFilter, path: String) -> Res<usize> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = usage_store::open_db()?;
        let csv = usage_store::export_logs_csv(&conn, &filter)?;
        let rows = csv.lines().count().saturating_sub(1);
        std::fs::write(&path, csv)?;
        Ok::<usize, anyhow::Error>(rows)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
async fn clear_usage_records() -> Res<()> {
    tauri::async_runtime::spawn_blocking(|| {
        let conn = usage_store::open_db()?;
        usage_store::clear_all_usage(&conn)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[tauri::command]
fn get_monitor_snapshot(mgr: tauri::State<'_, MonitorManager>) -> MonitorSnapshot {
    mgr.snapshot()
}

#[tauri::command]
async fn set_monitor_enabled(
    enabled: bool,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, MonitorManager>,
) -> Res<MonitorSnapshot> {
    let push: monitor::PushFn = Arc::new(move |payload: MonitorPush| {
        let _ = app.emit("monitor:update", payload);
    });
    Ok(mgr.set_enabled(enabled, push))
}

#[tauri::command]
fn refresh_monitor_sessions(mgr: tauri::State<'_, MonitorManager>) -> Vec<LiveGatewaySession> {
    mgr.refresh_sessions()
}

#[tauri::command]
fn clear_monitor_traces(app: tauri::AppHandle, mgr: tauri::State<'_, MonitorManager>) {
    let push: monitor::PushFn = Arc::new(move |payload: MonitorPush| {
        let _ = app.emit("monitor:update", payload);
    });
    mgr.clear(Some(&push));
}

#[tauri::command]
async fn export_monitor_json(
    path: String,
    trace_ids: Option<Vec<String>>,
    mgr: tauri::State<'_, MonitorManager>,
) -> Res<usize> {
    let traces = mgr.export_traces(trace_ids.as_deref());
    let count = traces.len();
    tauri::async_runtime::spawn_blocking(move || {
        let json = serde_json::to_vec_pretty(&traces)?;
        std::fs::write(&path, json)?;
        Ok::<usize, anyhow::Error>(count)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(err)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    aistudio::start_bridge_background();
    tauri::Builder::default()
        .manage(MonitorManager::new())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            get_state,
            save_global,
            save_card,
            delete_card,
            fetch_models,
            aistudio_bridge_status,
            aistudio_userscript,
            aistudio_bind_account,
            aistudio_fetch_models,
            card_status,
            card_logout,
            card_login,
            openai_browser_login,
            openai_cancel_login,
            openai_siwc_browser_login,
            openai_siwc_cancel_login,
            openai_device_start,
            openai_device_poll,
            antigravity_browser_login,
            antigravity_cancel_login,
            usage,
            save_profile,
            clone_profile,
            delete_profile,
            pwsh_status,
            install_pwsh,
            install_claude,
            recent_dirs,
            check_dir,
            launch,
            open_dir,
            open_url,
            add_to_path,
            import_claude,
            get_usage_dashboard,
            get_usage_logs,
            list_model_prices,
            save_model_price,
            delete_model_price,
            export_usage_csv,
            clear_usage_records,
            get_monitor_snapshot,
            set_monitor_enabled,
            refresh_monitor_sessions,
            clear_monitor_traces,
            export_monitor_json
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
