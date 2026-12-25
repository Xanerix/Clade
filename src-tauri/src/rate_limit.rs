//! 模型卡与模型级主动速率控制（仅在聚合模式本地网关进程内生效，不依赖 tauri）。
//!
//! 支持四个维度联合调度，超限时按 FIFO 排队平滑等待，客户端取消连接时自动释放队列与并发槽位：
//! - `max_concurrency`：同时在途请求上限（覆盖流式响应全生命周期）
//! - `min_interval_ms`：相邻两次请求发起之间的最小间隔（防瞬时突发）
//! - `rpm`：每分钟最大请求数（60 秒滑动窗口）
//! - `tpm`：每分钟最大 Token 数（60 秒滑动窗口；发送前按输入估算入账，响应完成后按实际用量校正并提前唤醒等待者）
//!
//! 卡级与模型级合并规则（按维度接管）：
//! - 模型级填写的维度由该模型代号独立计数并覆盖卡级同名维度（可收紧也可放宽，不被卡级掐死）；
//! - 模型级留空的维度继续沿用卡级共享限速器；
//! - 申请顺序固定为 `模型级 -> 卡级未覆盖维度`，单向加锁杜绝死锁，且某模型等待自身 TPM/RPM 时不会霸占卡级总并发槽位。

use crate::core::{Card, RateLimit};
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};
use tokio::sync::Notify;

const DEFAULT_WINDOW: Duration = Duration::from_secs(60);
/// 单张图片 / base64 文档附件的粗略 token 估算值，避免把几 MB 的 base64 字符误估成数十万 token
const BASE64_MEDIA_ESTIMATE_TOKENS: u64 = 1_600;

/// 标记参与本次限速调度的维度掩码，用于实现模型级按维度覆盖卡级配置。
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct LimitMask {
    pub rpm: bool,
    pub tpm: bool,
    pub max_concurrency: bool,
    pub min_interval_ms: bool,
}

impl LimitMask {
    pub fn from_config(cfg: &RateLimit) -> Self {
        Self {
            rpm: cfg.rpm.is_some_and(|n| n > 0),
            tpm: cfg.tpm.is_some_and(|n| n > 0),
            max_concurrency: cfg.max_concurrency.is_some_and(|n| n > 0),
            min_interval_ms: cfg.min_interval_ms.is_some_and(|n| n > 0),
        }
    }

    pub fn without(self, overridden: Self) -> Self {
        Self {
            rpm: self.rpm && !overridden.rpm,
            tpm: self.tpm && !overridden.tpm,
            max_concurrency: self.max_concurrency && !overridden.max_concurrency,
            min_interval_ms: self.min_interval_ms && !overridden.min_interval_ms,
        }
    }

    pub fn is_empty(self) -> bool {
        !self.rpm && !self.tpm && !self.max_concurrency && !self.min_interval_ms
    }
}

struct TpmEntry {
    id: u64,
    at: Instant,
    tokens: u64,
}

#[derive(Default)]
struct WindowState {
    cfg: RateLimit,
    in_flight: usize,
    req_times: VecDeque<Instant>,
    token_entries: VecDeque<TpmEntry>,
    last_dispatch: Option<Instant>,
    next_entry_id: u64,
    next_waiter_id: u64,
    /// 等待窗口或并发槽位的 FIFO 队列；仅队首允许争抢配额，避免惊群和后到小请求插队饿死大请求。
    waiters: VecDeque<(u64, Arc<Notify>)>,
}

impl WindowState {
    fn enqueue_waiter(&mut self, notify: Arc<Notify>) -> u64 {
        let id = self.next_waiter_id;
        self.next_waiter_id = self.next_waiter_id.wrapping_add(1);
        self.waiters.push_back((id, notify));
        id
    }

    fn is_front(&self, ticket: u64) -> bool {
        self.waiters.front().is_some_and(|(id, _)| *id == ticket)
    }

    /// 移除指定 ticket；若原本在队首且队列仍有后续等待者，返回新队首的通知器。
    fn remove_waiter(&mut self, ticket: u64) -> Option<Arc<Notify>> {
        let pos = self.waiters.iter().position(|(id, _)| *id == ticket)?;
        self.waiters.remove(pos);
        if pos == 0 {
            self.waiters.front().map(|(_, n)| Arc::clone(n))
        } else {
            None
        }
    }

    fn front_notify(&self) -> Option<Arc<Notify>> {
        self.waiters.front().map(|(_, n)| Arc::clone(n))
    }

    fn all_waiter_notifies(&self) -> Vec<Arc<Notify>> {
        self.waiters.iter().map(|(_, n)| Arc::clone(n)).collect()
    }
}

/// 取消安全的 FIFO 队列守卫：放行时在锁内显式出队；future 被取消 drop 时自动出队并唤醒新队首。
struct WaiterGuard {
    limiter: Arc<CardRateLimiter>,
    ticket: Option<u64>,
}

impl WaiterGuard {
    fn new(limiter: Arc<CardRateLimiter>, ticket: u64) -> Self {
        Self {
            limiter,
            ticket: Some(ticket),
        }
    }

    fn leave_locked(&mut self, state: &mut WindowState) -> Option<Arc<Notify>> {
        self.ticket.take().and_then(|id| state.remove_waiter(id))
    }
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let Some(id) = self.ticket.take() else {
            return;
        };
        let next = {
            let mut state = self.limiter.window.lock().unwrap_or_else(|e| e.into_inner());
            state.remove_waiter(id)
        };
        if let Some(n) = next {
            n.notify_one();
        }
    }
}

/// 单个限速桶（用于模型卡级或单个模型代号级）；支持运行期原地更新配置并保留滑动窗口与在途并发计数。
pub struct CardRateLimiter {
    window_dur: Duration,
    window: Mutex<WindowState>,
}

/// 单个限速桶的放行许可；持有期间占用在途并发计数，Drop 时自动归还并唤醒队首等待者。
pub struct RateLimitPermit {
    limiter: Arc<CardRateLimiter>,
    tpm_entry_id: Option<u64>,
    waited_ms: u64,
}

impl Drop for RateLimitPermit {
    fn drop(&mut self) {
        let front = {
            let mut state = self.limiter.window.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = state.in_flight.saturating_sub(1);
            state.front_notify()
        };
        if let Some(n) = front {
            n.notify_one();
        }
    }
}

impl RateLimitPermit {
    /// 本次请求在该限速桶上累计等待的毫秒数（0 表示直接放行）。
    pub fn waited_ms(&self) -> u64 {
        self.waited_ms
    }

    /// 响应完成后用上游返回的真实 token 消耗校正滑动窗口中的估算值。
    /// `actual_tokens == 0` 时直接删除该条目，避免 0-token 残留条目误阻塞超大请求。
    /// 若真实用量低于估算值，会立即精准唤醒队首等待者（避免惊群）。
    pub fn settle_tokens(&mut self, actual_tokens: u64) {
        let Some(id) = self.tpm_entry_id.take() else {
            return;
        };
        let front_notify = {
            let mut state = self.limiter.window.lock().unwrap_or_else(|e| e.into_inner());
            let reduced = if let Some(pos) = state.token_entries.iter().position(|e| e.id == id) {
                let prev = state.token_entries[pos].tokens;
                if actual_tokens == 0 {
                    state.token_entries.remove(pos);
                    prev > 0
                } else {
                    state.token_entries[pos].tokens = actual_tokens;
                    actual_tokens < prev
                }
            } else {
                false
            };
            if reduced { state.front_notify() } else { None }
        };
        if let Some(n) = front_notify {
            n.notify_one();
        }
    }

    /// 请求在发往上游前失败（或连不上上游）时，释放本次预估的 TPM 占用并唤醒队首等待者。
    pub fn cancel_tpm(&mut self) {
        self.settle_tokens(0);
    }
}

/// 内部信号：限速配置在等待期间发生热更新，需释放旧队列并按新快照重新调度。
struct ConfigReloaded;

impl CardRateLimiter {
    /// 按配置构建限速桶；全空时返回 None（热路径零开销）。
    pub fn new(cfg: RateLimit) -> Option<Arc<Self>> {
        Self::with_window(cfg, DEFAULT_WINDOW)
    }

    fn with_window(cfg: RateLimit, window_dur: Duration) -> Option<Arc<Self>> {
        if LimitMask::from_config(&cfg).is_empty() {
            return None;
        }
        Some(Self::new_unchecked(cfg, window_dur))
    }

    fn new_unchecked(cfg: RateLimit, window_dur: Duration) -> Arc<Self> {
        Arc::new(Self {
            window_dur,
            window: Mutex::new(WindowState {
                cfg,
                ..Default::default()
            }),
        })
    }

    /// 原地替换限速阈值，完整保留既有滑动窗口历史、最近发车时间与在途并发计数。
    fn set_cfg(&self, cfg: RateLimit) {
        let mut state = self.window.lock().unwrap_or_else(|e| e.into_inner());
        state.cfg = cfg;
    }

    /// 广播唤醒当前桶内所有等待者（用于配置热更新后立即重算等待时间或切换路由桶）。
    fn wake_all_waiters(&self) {
        let notifies = {
            let state = self.window.lock().unwrap_or_else(|e| e.into_inner());
            state.all_waiter_notifies()
        };
        for n in notifies {
            n.notify_one();
        }
    }

    /// 获取全部已配置维度的放行许可。
    pub async fn acquire(self: &Arc<Self>, estimated_tokens: u64) -> RateLimitPermit {
        let mask = {
            let state = self.window.lock().unwrap_or_else(|e| e.into_inner());
            LimitMask::from_config(&state.cfg)
        };
        self.acquire_masked(estimated_tokens, mask).await
    }

    fn effective_pacing(cfg: &RateLimit, mask: LimitMask) -> (Option<Duration>, Option<u32>, Option<u64>) {
        let min_interval = if mask.min_interval_ms {
            cfg.min_interval_ms.filter(|&n| n > 0).map(Duration::from_millis)
        } else {
            None
        };
        let rpm_limit = if mask.rpm {
            cfg.rpm.filter(|&n| n > 0)
        } else {
            None
        };
        let tpm_limit = if mask.tpm {
            cfg.tpm.filter(|&n| n > 0)
        } else {
            None
        };
        (min_interval, rpm_limit, tpm_limit)
    }

    fn conc_ok_locked(state: &WindowState, mask: LimitMask) -> bool {
        if !mask.max_concurrency {
            return true;
        }
        match state.cfg.max_concurrency.filter(|&n| n > 0) {
            Some(max) => state.in_flight < max as usize,
            None => true,
        }
    }

    /// 在已持有 `window` 锁的前提下，计算当前请求需等待的时长（只读不记账）。
    fn compute_wait_locked(
        &self,
        state: &mut WindowState,
        now: Instant,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> Duration {
        self.prune_locked(state, now);
        let (min_interval, rpm_limit, tpm_limit) = Self::effective_pacing(&state.cfg, mask);
        let mut wait = Duration::ZERO;

        if let (Some(min_iv), Some(last)) = (min_interval, state.last_dispatch) {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < min_iv {
                wait = wait.max(min_iv - elapsed);
            }
        }

        if let Some(rpm) = rpm_limit
            && state.req_times.len() >= rpm as usize
            && let Some(&oldest) = state.req_times.front()
        {
            let elapsed = now.saturating_duration_since(oldest);
            if elapsed < self.window_dur {
                wait = wait.max(self.window_dur - elapsed);
            }
        }

        if let Some(tpm) = tpm_limit {
            let used: u64 = state
                .token_entries
                .iter()
                .fold(0u64, |acc, e| acc.saturating_add(e.tokens));
            // 空窗口（used == 0）时单次超大请求直接放行，避免永久死锁或被已取消的 0-token 条目阻塞。
            if used > 0 && used.saturating_add(estimated_tokens) > tpm {
                let need_free = used.saturating_add(estimated_tokens) - tpm;
                let mut freed = 0u64;
                let mut target_at = state.token_entries.back().unwrap().at;
                for entry in &state.token_entries {
                    freed = freed.saturating_add(entry.tokens);
                    target_at = entry.at;
                    if freed >= need_free {
                        break;
                    }
                }
                let elapsed = now.saturating_duration_since(target_at);
                if elapsed < self.window_dur {
                    wait = wait.max(self.window_dur - elapsed);
                }
            }
        }

        wait
    }

    /// 在已持有 `window` 锁且确认可立即放行后，原子写入在途并发与 RPM/TPM/min_interval 记账。
    fn commit_window_locked(
        &self,
        state: &mut WindowState,
        now: Instant,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> Option<u64> {
        state.in_flight += 1;
        let (min_interval, rpm_limit, tpm_limit) = Self::effective_pacing(&state.cfg, mask);
        if min_interval.is_some() {
            state.last_dispatch = Some(now);
        }
        if rpm_limit.is_some() {
            state.req_times.push_back(now);
        }
        if tpm_limit.is_some() {
            let id = state.next_entry_id;
            state.next_entry_id = state.next_entry_id.wrapping_add(1);
            state.token_entries.push_back(TpmEntry {
                id,
                at: now,
                tokens: estimated_tokens,
            });
            Some(id)
        } else {
            None
        }
    }

    /// 仅按 `mask` 中启用的维度按 FIFO 顺序排队等待并返回放行许可。
    pub async fn acquire_masked(
        self: &Arc<Self>,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> RateLimitPermit {
        let start = Instant::now();
        let mut had_wait = false;
        match self
            .acquire_masked_versioned(estimated_tokens, mask, start, &mut had_wait, None)
            .await
        {
            Ok(p) => p,
            Err(ConfigReloaded) => unreachable!("无版本检查时不会触发配置重载信号"),
        }
    }

    /// 带版本检查的单桶 FIFO 等待；若等待期间 `version` 发生变化则返回 `Err(ConfigReloaded)` 以便调用方重评最新配置。
    async fn acquire_masked_versioned(
        self: &Arc<Self>,
        estimated_tokens: u64,
        mask: LimitMask,
        start: Instant,
        had_wait: &mut bool,
        version_check: Option<(&AtomicU64, u64)>,
    ) -> Result<RateLimitPermit, ConfigReloaded> {
        enum Step {
            Ready(RateLimitPermit, Option<Arc<Notify>>),
            WaitTurn(Arc<Notify>),
            SleepWindow(Duration, Arc<Notify>),
            Reload,
        }

        let mut my_notify: Option<Arc<Notify>> = None;
        let mut guard: Option<WaiterGuard> = None;

        loop {
            let step = {
                let mut state = self.window.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((ver, observed)) = version_check
                    && ver.load(Ordering::Acquire) != observed
                {
                    Step::Reload
                } else {
                    let blocked_by_queue = match guard.as_ref().and_then(|g| g.ticket) {
                        Some(t) => !state.is_front(t),
                        None => !state.waiters.is_empty(),
                    };

                    if blocked_by_queue {
                        *had_wait = true;
                        let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                        if guard.is_none() {
                            let ticket = state.enqueue_waiter(Arc::clone(notify));
                            guard = Some(WaiterGuard::new(Arc::clone(self), ticket));
                        }
                        Step::WaitTurn(Arc::clone(notify))
                    } else {
                        let now = Instant::now();
                        let w = self.compute_wait_locked(&mut state, now, estimated_tokens, mask);
                        let conc_ok = Self::conc_ok_locked(&state, mask);
                        if w.is_zero() && conc_ok {
                            let tpm_id = self.commit_window_locked(&mut state, now, estimated_tokens, mask);
                            let next_front = guard.as_mut().and_then(|g| g.leave_locked(&mut state));
                            let permit = RateLimitPermit {
                                limiter: Arc::clone(self),
                                tpm_entry_id: tpm_id,
                                waited_ms: if *had_wait { start.elapsed().as_millis() as u64 } else { 0 },
                            };
                            Step::Ready(permit, next_front)
                        } else if !w.is_zero() {
                            *had_wait = true;
                            let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                            if guard.is_none() {
                                let ticket = state.enqueue_waiter(Arc::clone(notify));
                                guard = Some(WaiterGuard::new(Arc::clone(self), ticket));
                            }
                            Step::SleepWindow(w, Arc::clone(notify))
                        } else {
                            *had_wait = true;
                            let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                            if guard.is_none() {
                                let ticket = state.enqueue_waiter(Arc::clone(notify));
                                guard = Some(WaiterGuard::new(Arc::clone(self), ticket));
                            }
                            Step::WaitTurn(Arc::clone(notify))
                        }
                    }
                }
            };

            match step {
                Step::Ready(permit, next_front) => {
                    if let Some(n) = next_front {
                        n.notify_one();
                    }
                    return Ok(permit);
                }
                Step::Reload => return Err(ConfigReloaded),
                Step::WaitTurn(notify) => {
                    notify.notified().await;
                }
                Step::SleepWindow(wait, notify) => {
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = notify.notified() => {}
                    }
                }
            }
        }
    }

    fn prune_locked(&self, state: &mut WindowState, now: Instant) {
        while let Some(&front) = state.req_times.front() {
            if now.saturating_duration_since(front) >= self.window_dur {
                state.req_times.pop_front();
            } else {
                break;
            }
        }
        while let Some(front) = state.token_entries.front() {
            if now.saturating_duration_since(front.at) >= self.window_dur {
                state.token_entries.pop_front();
            } else {
                break;
            }
        }
    }
}

struct RouteBuckets {
    card: Option<(Arc<CardRateLimiter>, LimitMask)>,
    models: HashMap<String, (Arc<CardRateLimiter>, LimitMask)>,
    last_card_cfg: Option<RateLimit>,
    last_model_cfgs: HashMap<String, RateLimit>,
}

/// 一条网关路由（一张模型卡）的组合限速器：管理卡级共享桶 + 各模型代号独立覆盖桶。
/// 支持运行期原地热更新，全空时热路径仅需一次原子加载即可跳过。
pub struct RouteRateLimiter {
    window_dur: Duration,
    active: AtomicBool,
    version: AtomicU64,
    buckets: RwLock<RouteBuckets>,
}

/// 组合放行许可（最多包含一份模型级许可与一份卡级未覆盖维度许可）。
pub struct CombinedPermit {
    model: Option<RateLimitPermit>,
    card: Option<RateLimitPermit>,
    waited_ms: u64,
}

impl CombinedPermit {
    pub fn waited_ms(&self) -> u64 {
        self.waited_ms
    }

    pub fn settle_tokens(&mut self, actual_tokens: u64) {
        if let Some(p) = self.model.as_mut() {
            p.settle_tokens(actual_tokens);
        }
        if let Some(p) = self.card.as_mut() {
            p.settle_tokens(actual_tokens);
        }
    }

    pub fn cancel_tpm(&mut self) {
        if let Some(p) = self.model.as_mut() {
            p.cancel_tpm();
        }
        if let Some(p) = self.card.as_mut() {
            p.cancel_tpm();
        }
    }
}

impl RouteRateLimiter {
    /// 始终为路由构建可热更新的限速器；初始未配置任何限速时处于休眠态（热路径仅一次原子加载）。
    pub fn from_card(card: &Card) -> Self {
        Self::from_card_with_window(card, DEFAULT_WINDOW)
    }

    /// 按模型卡及其 `model_list` 构建路由限速器；卡级与全部模型都未配置限速时返回 None。
    pub fn new(card: &Card) -> Option<Self> {
        Self::with_window(card, DEFAULT_WINDOW)
    }

    fn from_card_with_window(card: &Card, window_dur: Duration) -> Self {
        let last_card_cfg = card.rate_limit.clone().and_then(|c| c.normalized());
        let card_lim = last_card_cfg.clone().map(|cfg| {
            let mask = LimitMask::from_config(&cfg);
            (CardRateLimiter::new_unchecked(cfg, window_dur), mask)
        });

        let mut models = HashMap::new();
        let mut last_model_cfgs = HashMap::new();
        for m in &card.model_list {
            if let Some(cfg) = m.rate_limit.clone().and_then(|c| c.normalized()) {
                let mask = LimitMask::from_config(&cfg);
                models.insert(m.id.clone(), (CardRateLimiter::new_unchecked(cfg.clone(), window_dur), mask));
                last_model_cfgs.insert(m.id.clone(), cfg);
            }
        }

        let is_active = card_lim.is_some() || !models.is_empty();
        Self {
            window_dur,
            active: AtomicBool::new(is_active),
            version: AtomicU64::new(0),
            buckets: RwLock::new(RouteBuckets {
                card: card_lim,
                models,
                last_card_cfg,
                last_model_cfgs,
            }),
        }
    }

    fn with_window(card: &Card, window_dur: Duration) -> Option<Self> {
        let limiter = Self::from_card_with_window(card, window_dur);
        limiter.is_active().then_some(limiter)
    }

    /// 当前是否配置了任意生效的卡级或模型级限速。
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// 运行期热更新卡级与各模型覆写限速，返回配置是否实际发生变化：
    /// - 已有桶原地更新阈值，保留滑动窗口历史与在途并发计数，避免重置窗口导致瞬时超发；
    /// - 新增/移除的维度立即生效，并唤醒所有排队等待者重新评估新阈值；
    /// - 若配置与当前完全一致则不做无谓唤醒。
    pub fn update(&self, card_limit: Option<RateLimit>, model_limits: HashMap<String, RateLimit>) -> bool {
        let norm_card = card_limit.and_then(|r| r.normalized());
        let norm_models: HashMap<String, RateLimit> = model_limits
            .into_iter()
            .filter_map(|(k, v)| v.normalized().map(|rl| (k, rl)))
            .collect();

        let to_wake = {
            let mut guard = self.buckets.write().unwrap_or_else(|e| e.into_inner());
            if guard.last_card_cfg == norm_card && guard.last_model_cfgs == norm_models {
                return false;
            }
            let mut wake_list: Vec<Arc<CardRateLimiter>> = Vec::new();

            match (norm_card.clone(), guard.card.take()) {
                (Some(new_cfg), Some((lim, _))) => {
                    let mask = LimitMask::from_config(&new_cfg);
                    lim.set_cfg(new_cfg);
                    wake_list.push(Arc::clone(&lim));
                    guard.card = Some((lim, mask));
                }
                (Some(new_cfg), None) => {
                    let mask = LimitMask::from_config(&new_cfg);
                    guard.card = Some((CardRateLimiter::new_unchecked(new_cfg, self.window_dur), mask));
                }
                (None, Some((old_lim, _))) => {
                    old_lim.set_cfg(RateLimit::default());
                    wake_list.push(old_lim);
                }
                (None, None) => {}
            }

            let old_models = std::mem::take(&mut guard.models);
            let mut next_models = HashMap::with_capacity(norm_models.len());

            for (model_id, (old_lim, _)) in old_models {
                if let Some(new_cfg) = norm_models.get(&model_id) {
                    let mask = LimitMask::from_config(new_cfg);
                    old_lim.set_cfg(new_cfg.clone());
                    wake_list.push(Arc::clone(&old_lim));
                    next_models.insert(model_id, (old_lim, mask));
                } else {
                    old_lim.set_cfg(RateLimit::default());
                    wake_list.push(old_lim);
                }
            }
            for (model_id, new_cfg) in &norm_models {
                if !next_models.contains_key(model_id) {
                    let mask = LimitMask::from_config(new_cfg);
                    next_models.insert(
                        model_id.clone(),
                        (CardRateLimiter::new_unchecked(new_cfg.clone(), self.window_dur), mask),
                    );
                }
            }

            guard.models = next_models;
            guard.last_card_cfg = norm_card;
            guard.last_model_cfgs = norm_models;
            let is_active = guard.card.is_some() || !guard.models.is_empty();
            self.active.store(is_active, Ordering::Release);
            // 先 Release 更新版本号，释放 buckets 写锁后再唤醒所有等待者，杜绝丢失唤醒。
            self.version.fetch_add(1, Ordering::Release);
            wake_list
        };

        for lim in to_wake {
            lim.wake_all_waiters();
        }
        true
    }

    /// 按模型卡配置热更新限速（官方卡自动清空），返回是否实际变更。
    pub fn update_from_card(&self, card: &Card) -> bool {
        if card.kind == crate::core::CardKind::Official {
            return self.update(None, HashMap::new());
        }
        let model_limits = card
            .model_list
            .iter()
            .filter_map(|m| m.rate_limit.clone().and_then(|r| r.normalized()).map(|rl| (m.id.clone(), rl)))
            .collect();
        self.update(card.rate_limit.clone(), model_limits)
    }

    /// 指定上游模型是否生效 TPM 限制（未生效时无需遍历请求体估算 token）。
    pub fn has_tpm_for(&self, model: &str) -> bool {
        if !self.is_active() {
            return false;
        }
        let guard = self.buckets.read().unwrap_or_else(|e| e.into_inner());
        if let Some((_, m_mask)) = guard.models.get(model)
            && m_mask.tpm
        {
            return true;
        }
        guard.card.as_ref().is_some_and(|(_, c_mask)| c_mask.tpm)
    }

    /// 联合等待「模型级独立维度 + 卡级未覆盖维度」放行许可（固定估算值入口）。
    pub async fn acquire(&self, model: &str, estimated_tokens: u64) -> Option<CombinedPermit> {
        self.acquire_with_estimator(model, || estimated_tokens).await
    }

    /// 联合等待「模型级独立维度 + 卡级未覆盖维度」放行许可，支持按需懒估算 TPM 与配置热更新即时重评估：
    /// - 未启用 TPM 时不调用 `estimate`；若等待期间热更新启用了 TPM，自动补算一次并缓存；
    /// - 模型桶未就绪时不占用卡级队列，避免单模型限速头队阻塞同卡其他模型；
    /// - 仅在两层同时满足条件时，按固定锁序（先模型桶后卡级桶）原子记账；取消安全、零配额泄漏。
    pub async fn acquire_with_estimator<F>(&self, model: &str, mut estimate: F) -> Option<CombinedPermit>
    where
        F: FnMut() -> u64,
    {
        if !self.is_active() {
            return None;
        }
        let start = Instant::now();
        let mut had_wait = false;
        let mut cached_est: Option<u64> = None;

        loop {
            let observed_ver = self.version.load(Ordering::Acquire);
            let (model_entry, card_entry) = {
                let guard = self.buckets.read().unwrap_or_else(|e| e.into_inner());
                let m = guard.models.get(model).map(|(l, mask)| (Arc::clone(l), *mask));
                let c = guard.card.as_ref().map(|(l, mask)| (Arc::clone(l), *mask));
                (m, c)
            };

            match (model_entry, card_entry) {
                (None, None) => return None,
                (None, Some((c_lim, c_mask))) => {
                    let est = if c_mask.tpm { *cached_est.get_or_insert_with(&mut estimate) } else { 0 };
                    match c_lim
                        .acquire_masked_versioned(est, c_mask, start, &mut had_wait, Some((&self.version, observed_ver)))
                        .await
                    {
                        Ok(c_permit) => {
                            let waited = c_permit.waited_ms();
                            return Some(CombinedPermit {
                                model: None,
                                card: Some(c_permit),
                                waited_ms: waited,
                            });
                        }
                        Err(ConfigReloaded) => continue,
                    }
                }
                (Some((m_lim, m_mask)), None) => {
                    let est = if m_mask.tpm { *cached_est.get_or_insert_with(&mut estimate) } else { 0 };
                    match m_lim
                        .acquire_masked_versioned(est, m_mask, start, &mut had_wait, Some((&self.version, observed_ver)))
                        .await
                    {
                        Ok(m_permit) => {
                            let waited = m_permit.waited_ms();
                            return Some(CombinedPermit {
                                model: Some(m_permit),
                                card: None,
                                waited_ms: waited,
                            });
                        }
                        Err(ConfigReloaded) => continue,
                    }
                }
                (Some((m_lim, m_mask)), Some((c_lim, c_mask))) => {
                    let rem_card = c_mask.without(m_mask);
                    if rem_card.is_empty() {
                        let est = if m_mask.tpm { *cached_est.get_or_insert_with(&mut estimate) } else { 0 };
                        match m_lim
                            .acquire_masked_versioned(est, m_mask, start, &mut had_wait, Some((&self.version, observed_ver)))
                            .await
                        {
                            Ok(m_permit) => {
                                let waited = m_permit.waited_ms();
                                return Some(CombinedPermit {
                                    model: Some(m_permit),
                                    card: None,
                                    waited_ms: waited,
                                });
                            }
                            Err(ConfigReloaded) => continue,
                        }
                    }

                    let est = if m_mask.tpm || rem_card.tpm {
                        *cached_est.get_or_insert_with(&mut estimate)
                    } else {
                        0
                    };
                    match self
                        .acquire_dual_versioned(&m_lim, m_mask, &c_lim, rem_card, est, start, &mut had_wait, observed_ver)
                        .await
                    {
                        Ok(permit) => return Some(permit),
                        Err(ConfigReloaded) => continue,
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn acquire_dual_versioned(
        &self,
        m_lim: &Arc<CardRateLimiter>,
        m_mask: LimitMask,
        c_lim: &Arc<CardRateLimiter>,
        rem_card: LimitMask,
        estimated_tokens: u64,
        start: Instant,
        had_wait: &mut bool,
        observed_ver: u64,
    ) -> Result<CombinedPermit, ConfigReloaded> {
        enum DualStep {
            Ready(CombinedPermit, Option<Arc<Notify>>, Option<Arc<Notify>>),
            WaitTurn(Arc<Notify>, Option<Arc<Notify>>),
            SleepWindow(Duration, Arc<Notify>, Option<Arc<Notify>>),
            Reload,
        }

        let mut my_notify: Option<Arc<Notify>> = None;
        let mut m_guard: Option<WaiterGuard> = None;
        let mut c_guard: Option<WaiterGuard> = None;

        loop {
            // 固定锁序：始终先锁模型桶、再锁卡级桶，数学上杜绝死锁。
            let step = {
                let mut m_state = m_lim.window.lock().unwrap_or_else(|e| e.into_inner());
                let mut c_state = c_lim.window.lock().unwrap_or_else(|e| e.into_inner());

                if self.version.load(Ordering::Acquire) != observed_ver {
                    DualStep::Reload
                } else {
                    let m_blocked = match m_guard.as_ref().and_then(|g| g.ticket) {
                        Some(t) => !m_state.is_front(t),
                        None => !m_state.waiters.is_empty(),
                    };

                    if m_blocked {
                        *had_wait = true;
                        let next_c = c_guard.as_mut().and_then(|g| g.leave_locked(&mut c_state));
                        c_guard = None;
                        let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                        if m_guard.is_none() {
                            let t = m_state.enqueue_waiter(Arc::clone(notify));
                            m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                        }
                        DualStep::WaitTurn(Arc::clone(notify), next_c)
                    } else {
                        let now = Instant::now();
                        let w_m = m_lim.compute_wait_locked(&mut m_state, now, estimated_tokens, m_mask);
                        let m_conc_ok = CardRateLimiter::conc_ok_locked(&m_state, m_mask);

                        if !w_m.is_zero() || !m_conc_ok {
                            // 模型桶未就绪时不占卡级队列，避免头队阻塞同卡其他模型
                            *had_wait = true;
                            let next_c = c_guard.as_mut().and_then(|g| g.leave_locked(&mut c_state));
                            c_guard = None;
                            let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                            if m_guard.is_none() {
                                let t = m_state.enqueue_waiter(Arc::clone(notify));
                                m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                            }
                            if !w_m.is_zero() {
                                DualStep::SleepWindow(w_m, Arc::clone(notify), next_c)
                            } else {
                                DualStep::WaitTurn(Arc::clone(notify), next_c)
                            }
                        } else {
                            // 模型桶已就绪，检查卡级未覆盖维度
                            let c_blocked = match c_guard.as_ref().and_then(|g| g.ticket) {
                                Some(t) => !c_state.is_front(t),
                                None => !c_state.waiters.is_empty(),
                            };

                            if c_blocked {
                                *had_wait = true;
                                let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                                if m_guard.is_none() {
                                    let t = m_state.enqueue_waiter(Arc::clone(notify));
                                    m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                                }
                                if c_guard.is_none() {
                                    let t = c_state.enqueue_waiter(Arc::clone(notify));
                                    c_guard = Some(WaiterGuard::new(Arc::clone(c_lim), t));
                                }
                                DualStep::WaitTurn(Arc::clone(notify), None)
                            } else {
                                let w_c = c_lim.compute_wait_locked(&mut c_state, now, estimated_tokens, rem_card);
                                let c_conc_ok = CardRateLimiter::conc_ok_locked(&c_state, rem_card);
                                if w_c.is_zero() && c_conc_ok {
                                    let m_tpm =
                                        m_lim.commit_window_locked(&mut m_state, now, estimated_tokens, m_mask);
                                    let c_tpm =
                                        c_lim.commit_window_locked(&mut c_state, now, estimated_tokens, rem_card);
                                    let next_m = m_guard.as_mut().and_then(|g| g.leave_locked(&mut m_state));
                                    let next_c = c_guard.as_mut().and_then(|g| g.leave_locked(&mut c_state));
                                    let waited_ms = if *had_wait { start.elapsed().as_millis() as u64 } else { 0 };
                                    let permit = CombinedPermit {
                                        model: Some(RateLimitPermit {
                                            limiter: Arc::clone(m_lim),
                                            tpm_entry_id: m_tpm,
                                            waited_ms,
                                        }),
                                        card: Some(RateLimitPermit {
                                            limiter: Arc::clone(c_lim),
                                            tpm_entry_id: c_tpm,
                                            waited_ms,
                                        }),
                                        waited_ms,
                                    };
                                    DualStep::Ready(permit, next_m, next_c)
                                } else {
                                    *had_wait = true;
                                    let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                                    if m_guard.is_none() {
                                        let t = m_state.enqueue_waiter(Arc::clone(notify));
                                        m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                                    }
                                    if c_guard.is_none() {
                                        let t = c_state.enqueue_waiter(Arc::clone(notify));
                                        c_guard = Some(WaiterGuard::new(Arc::clone(c_lim), t));
                                    }
                                    if !w_c.is_zero() {
                                        DualStep::SleepWindow(w_c, Arc::clone(notify), None)
                                    } else {
                                        DualStep::WaitTurn(Arc::clone(notify), None)
                                    }
                                }
                            }
                        }
                    }
                }
            };

            match step {
                DualStep::Ready(permit, next_m, next_c) => {
                    if let Some(n) = next_m {
                        n.notify_one();
                    }
                    if let Some(n) = next_c {
                        n.notify_one();
                    }
                    return Ok(permit);
                }
                DualStep::Reload => return Err(ConfigReloaded),
                DualStep::WaitTurn(notify, next_c) => {
                    if let Some(n) = next_c {
                        n.notify_one();
                    }
                    notify.notified().await;
                }
                DualStep::SleepWindow(wait, notify, next_c) => {
                    if let Some(n) = next_c {
                        n.notify_one();
                    }
                    tokio::select! {
                        _ = tokio::time::sleep(wait) => {}
                        _ = notify.notified() => {}
                    }
                }
            }
        }
    }
}

/// 粗略估算 Anthropic Messages 请求体的输入 token 数，供 TPM 发送前预扣使用。
///
/// 策略：
/// - ASCII 字符按约 4 字节 ≈ 1 token，非 ASCII（如中文）按约 1 字符 ≈ 1 token；
/// - 跳过 `source.type == "base64"` 中的超长原始数据，按固定媒体开销估算，避免单张截图虚高几十万 token；
/// - 下限为 1。
pub fn estimate_request_tokens(body: &Value) -> u64 {
    let mut ascii_bytes = 0u64;
    let mut non_ascii_chars = 0u64;
    let mut media_tokens = 0u64;

    fn walk(v: &Value, ascii: &mut u64, non_ascii: &mut u64, media: &mut u64) {
        match v {
            Value::Null | Value::Bool(_) => *ascii += 4,
            Value::Number(_) => *ascii += 6,
            Value::String(s) => {
                // 快路径：纯 ASCII 文本（代码/JSON/英文）直接 O(1) 计字节数，避免逐 UTF-8 字符解码
                if s.is_ascii() {
                    *ascii += s.len() as u64;
                } else {
                    for ch in s.chars() {
                        if ch.is_ascii() {
                            *ascii += 1;
                        } else {
                            *non_ascii += 1;
                        }
                    }
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    walk(item, ascii, non_ascii, media);
                }
            }
            Value::Object(map) => {
                // Anthropic 图片/文档 base64 块：{"type": "base64", "media_type": ..., "data": "..."}
                if map.get("type").and_then(Value::as_str) == Some("base64")
                    && map.get("data").and_then(Value::as_str).is_some()
                {
                    *media += BASE64_MEDIA_ESTIMATE_TOKENS;
                    return;
                }
                for (k, val) in map {
                    *ascii += k.len() as u64 + 2;
                    walk(val, ascii, non_ascii, media);
                }
            }
        }
    }

    if let Some(obj) = body.as_object() {
        for key in ["system", "messages", "tools"] {
            if let Some(val) = obj.get(key) {
                walk(val, &mut ascii_bytes, &mut non_ascii_chars, &mut media_tokens);
            }
        }
    } else {
        walk(body, &mut ascii_bytes, &mut non_ascii_chars, &mut media_tokens);
    }

    let text_tokens = ascii_bytes.div_ceil(4).saturating_add(non_ascii_chars);
    text_tokens.saturating_add(media_tokens).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CardModel;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn empty_config_returns_none() {
        assert!(CardRateLimiter::new(RateLimit::default()).is_none());
    }

    #[test]
    fn estimate_tokens_handles_text_cjk_and_base64_image() {
        let small = json!({
            "system": "You are a helpful assistant.",
            "messages": [{"role": "user", "content": "你好世界"}]
        });
        let small_est = estimate_request_tokens(&small);
        assert!(small_est >= 10 && small_est <= 60, "small_est={small_est}");

        // 200KB base64 图片不应被误估为数万 token
        let big_b64 = "A".repeat(200_000);
        let with_img = json!({
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "描述这张图"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": big_b64}}
                ]
            }]
        });
        let img_est = estimate_request_tokens(&with_img);
        assert!(
            img_est >= BASE64_MEDIA_ESTIMATE_TOKENS && img_est < BASE64_MEDIA_ESTIMATE_TOKENS + 200,
            "img_est={img_est}"
        );
    }

    #[tokio::test]
    async fn min_interval_paces_consecutive_requests() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                min_interval_ms: Some(80),
                ..Default::default()
            },
            Duration::from_secs(60),
        )
        .unwrap();

        let t0 = Instant::now();
        let p1 = limiter.acquire(10).await;
        assert_eq!(p1.waited_ms(), 0);
        drop(p1);

        let p2 = limiter.acquire(10).await;
        let elapsed = t0.elapsed();
        assert!(elapsed >= Duration::from_millis(70), "elapsed={elapsed:?}");
        assert!(p2.waited_ms() >= 60, "waited={}", p2.waited_ms());
    }

    #[tokio::test]
    async fn max_concurrency_caps_inflight_and_releases_on_drop() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                max_concurrency: Some(2),
                ..Default::default()
            },
            Duration::from_secs(60),
        )
        .unwrap();

        let inflight = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let lim = Arc::clone(&limiter);
            let inf = Arc::clone(&inflight);
            let max_s = Arc::clone(&max_seen);
            handles.push(tokio::spawn(async move {
                let _permit = lim.acquire(10).await;
                let cur = inf.fetch_add(1, Ordering::SeqCst) + 1;
                max_s.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                inf.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_seen.load(Ordering::SeqCst), 2);
        assert_eq!(inflight.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn rpm_sliding_window_waits_for_oldest_expiry() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                rpm: Some(2),
                ..Default::default()
            },
            Duration::from_millis(120),
        )
        .unwrap();

        let t0 = Instant::now();
        let _p1 = limiter.acquire(10).await;
        let _p2 = limiter.acquire(10).await;
        // 第 3 次必须等第 1 次滑出 120ms 窗口
        let p3 = limiter.acquire(10).await;
        let elapsed = t0.elapsed();
        assert!(elapsed >= Duration::from_millis(105), "elapsed={elapsed:?}");
        assert!(p3.waited_ms() >= 90, "waited={}", p3.waited_ms());
    }

    #[tokio::test]
    async fn tpm_settle_wakes_waiter_early_and_oversized_request_never_deadlocks() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                tpm: Some(100),
                ..Default::default()
            },
            Duration::from_secs(5),
        )
        .unwrap();

        // 第 1 次预估 90 token（占用 90/100）
        let mut p1 = limiter.acquire(90).await;

        // 第 2 次预估 50 token（90+50 > 100），正常需等 5 秒；
        // 但 50ms 后第 1 次按实际 20 token 结算，窗口余量变为 80 >= 50，应提前被唤醒！
        let lim2 = Arc::clone(&limiter);
        let waiter = tokio::spawn(async move {
            let t0 = Instant::now();
            let p2 = lim2.acquire(50).await;
            (t0.elapsed(), p2)
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        p1.settle_tokens(20);
        drop(p1);

        let (waited, _p2) = waiter.await.unwrap();
        assert!(
            waited >= Duration::from_millis(40) && waited < Duration::from_millis(800),
            "预期被 settle_tokens 提前唤醒，实际等待 {waited:?}"
        );

        // 超大请求（单次 500 > 100）在空窗口时必须直接放行，不死锁
        let limiter_big = CardRateLimiter::with_window(
            RateLimit {
                tpm: Some(100),
                ..Default::default()
            },
            Duration::from_millis(100),
        )
        .unwrap();
        let p_big = limiter_big.acquire(500).await;
        assert_eq!(p_big.waited_ms(), 0);
    }

    #[tokio::test]
    async fn cancelled_waiter_does_not_leak_slot_or_quota() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                max_concurrency: Some(1),
                rpm: Some(1),
                ..Default::default()
            },
            Duration::from_millis(120),
        )
        .unwrap();

        let p1 = limiter.acquire(10).await;

        // 启动一个等待者并在 30ms 后取消
        let lim_cancel = Arc::clone(&limiter);
        let cancelled = tokio::time::timeout(Duration::from_millis(30), lim_cancel.acquire(10)).await;
        assert!(cancelled.is_err());

        // 释放 p1，等待窗口滑过后，新请求应顺利拿到并发槽位和 RPM 配额
        drop(p1);
        tokio::time::sleep(Duration::from_millis(130)).await;
        let p2 = tokio::time::timeout(Duration::from_millis(100), limiter.acquire(10))
            .await
            .expect("取消后的等待者不应泄漏槽位或配额");
        assert_eq!(p2.waited_ms(), 0);
    }

    #[tokio::test]
    async fn per_model_tpm_overrides_card_and_isolates_buckets() {
        // 卡级设总并发 1 + 默认 TPM 100；
        // pro 单独覆写 TPM 80；flash 单独覆写 TPM 1000（高于卡级默认，不应被卡级 100 掐死）
        let card = Card {
            id: "gem".into(),
            rate_limit: Some(RateLimit {
                max_concurrency: Some(1),
                tpm: Some(100),
                ..Default::default()
            }),
            model_list: vec![
                CardModel {
                    id: "pro".into(),
                    context: 200_000,
                    rate_limit: Some(RateLimit {
                        tpm: Some(80),
                        ..Default::default()
                    }),
                },
                CardModel {
                    id: "flash".into(),
                    context: 200_000,
                    rate_limit: Some(RateLimit {
                        tpm: Some(1000),
                        ..Default::default()
                    }),
                },
            ],
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::with_window(&card, Duration::from_millis(150)).unwrap());

        // 1. pro 先消费 70/80 TPM 并释放并发
        let p_pro1 = route.acquire("pro", 70).await.unwrap();
        assert_eq!(p_pro1.waited_ms(), 0);
        drop(p_pro1);

        // 2. pro 再来一次 50（70+50 > 80），需等 150ms；在它等待自身 TPM 期间不应霸占卡级总并发！
        let route_pro = Arc::clone(&route);
        let pro_waiter = tokio::spawn(async move { route_pro.acquire("pro", 50).await.unwrap() });
        tokio::time::sleep(Duration::from_millis(20)).await;

        // 3. 此时 flash 连续发两次 400 token（合计 800 <= 1000，远超卡级 100），应立刻无等待放行
        let p_f1 = tokio::time::timeout(Duration::from_millis(50), route.acquire("flash", 400))
            .await
            .expect("pro 等自身 TPM 不应阻塞 flash")
            .unwrap();
        assert_eq!(p_f1.waited_ms(), 0);
        drop(p_f1);

        let p_f2 = tokio::time::timeout(Duration::from_millis(50), route.acquire("flash", 400))
            .await
            .expect("flash 覆写 TPM=1000 不应被卡级 TPM=100 掐死")
            .unwrap();
        assert_eq!(p_f2.waited_ms(), 0);
        drop(p_f2);

        // 4. pro 的第 2 次请求最终在窗口过期后顺利放行
        let p_pro2 = pro_waiter.await.unwrap();
        assert!(p_pro2.waited_ms() >= 100, "pro2 waited={}", p_pro2.waited_ms());
    }

    #[tokio::test]
    async fn cancel_tpm_removes_zero_entry_so_oversized_request_passes_immediately() {
        let limiter = CardRateLimiter::with_window(
            RateLimit {
                tpm: Some(100),
                ..Default::default()
            },
            Duration::from_secs(5),
        )
        .unwrap();

        let mut p1 = limiter.acquire(80).await;
        p1.cancel_tpm();
        drop(p1);

        // 窗口已无有效 token（used == 0），超大请求 500 必须立即放行，不能被 0-token 残留阻塞 5 秒
        let p_big = tokio::time::timeout(Duration::from_millis(100), limiter.acquire(500))
            .await
            .expect("cancel_tpm 后窗口为空，超大请求应立即放行");
        assert_eq!(p_big.waited_ms(), 0);
    }

    #[tokio::test]
    async fn combined_route_cancel_does_not_leak_model_rpm() {
        let card = Card {
            id: "c1".into(),
            rate_limit: Some(RateLimit {
                max_concurrency: Some(1),
                ..Default::default()
            }),
            model_list: vec![CardModel {
                id: "m1".into(),
                context: 200_000,
                rate_limit: Some(RateLimit {
                    rpm: Some(1),
                    ..Default::default()
                }),
            }],
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::with_window(&card, Duration::from_secs(5)).unwrap());
        // 用卡级无覆盖的模型占住唯一卡级并发槽位
        let holder = route.acquire("other", 10).await.unwrap();

        // m1 请求因卡级并发满而阻塞，随后被取消：绝不能提前消耗 m1 的 RPM=1 配额
        let cancelled = tokio::time::timeout(Duration::from_millis(30), route.acquire("m1", 10)).await;
        assert!(cancelled.is_err());

        drop(holder);
        let p_m1 = tokio::time::timeout(Duration::from_millis(100), route.acquire("m1", 10))
            .await
            .expect("取消后的 m1 等待者不应泄漏模型级 RPM")
            .unwrap();
        assert_eq!(p_m1.waited_ms(), 0);
    }

    #[tokio::test]
    async fn live_update_wakes_waiting_request_when_relaxed_or_cleared() {
        let card = Card {
            id: "c1".into(),
            rate_limit: Some(RateLimit {
                rpm: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::from_card_with_window(&card, Duration::from_secs(5)));

        // 第 1 次占满 RPM=1（5 秒窗口）
        let p1 = route.acquire("m1", 10).await.unwrap();
        drop(p1);

        // 第 2 次进入 5 秒等待
        let route_bg = Arc::clone(&route);
        let waiter = tokio::spawn(async move {
            let t0 = Instant::now();
            let p2 = route_bg.acquire("m1", 10).await;
            (t0.elapsed(), p2)
        });

        tokio::time::sleep(Duration::from_millis(40)).await;
        // 放宽 RPM 到 3，等待者应立刻提前唤醒
        assert!(route.update(
            Some(RateLimit {
                rpm: Some(3),
                ..Default::default()
            }),
            HashMap::new(),
        ));
        // 重复推送完全相同的配置应返回 changed = false
        assert!(!route.update(
            Some(RateLimit {
                rpm: Some(3),
                ..Default::default()
            }),
            HashMap::new(),
        ));

        let (elapsed, p2) = tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("放宽 RPM 后等待者应立刻被唤醒")
            .unwrap();
        assert!(p2.is_some());
        assert!(elapsed < Duration::from_millis(500), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn live_update_tighten_rpm_preserves_existing_window() {
        let card = Card {
            id: "c1".into(),
            rate_limit: Some(RateLimit {
                rpm: Some(5),
                ..Default::default()
            }),
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::from_card_with_window(&card, Duration::from_millis(140)));

        // 先消费 2 次请求
        drop(route.acquire("m1", 10).await.unwrap());
        drop(route.acquire("m1", 10).await.unwrap());

        // 原地收紧 RPM 到 2：必须保留刚才的 2 条记录，第 3 次必须等窗口滑过而不能瞬间放行
        assert!(route.update(
            Some(RateLimit {
                rpm: Some(2),
                ..Default::default()
            }),
            HashMap::new(),
        ));

        let t0 = Instant::now();
        let p3 = route.acquire("m1", 10).await.unwrap();
        let elapsed = t0.elapsed();
        assert!(elapsed >= Duration::from_millis(100), "收紧 RPM 应保留既有窗口历史，实际 {elapsed:?}");
        assert!(p3.waited_ms() >= 90, "waited={}", p3.waited_ms());
    }

    #[tokio::test]
    async fn live_update_max_concurrency_scale_up_and_down_safely() {
        let card = Card {
            id: "c1".into(),
            rate_limit: Some(RateLimit {
                max_concurrency: Some(3),
                ..Default::default()
            }),
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::from_card_with_window(&card, Duration::from_secs(5)));

        // 先占满 3 个在途并发
        let p1 = route.acquire("m1", 10).await.unwrap();
        let p2 = route.acquire("m1", 10).await.unwrap();
        let p3 = route.acquire("m1", 10).await.unwrap();

        // 动态缩容到 max_concurrency = 1
        assert!(route.update(
            Some(RateLimit {
                max_concurrency: Some(1),
                ..Default::default()
            }),
            HashMap::new(),
        ));

        // 排队者在第 1、2 个在途释放后（仍剩余 1 个在途 == 上限 1）不能放行；直到全部释放（in_flight == 0 < 1）才放行
        let route_bg = Arc::clone(&route);
        let waiter = tokio::spawn(async move { route_bg.acquire("m1", 10).await.unwrap() });

        tokio::time::sleep(Duration::from_millis(25)).await;
        drop(p1);
        drop(p2);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished(), "in_flight=1 仍达到新上限 1，不应提前放行");

        // 动态扩容到 max_concurrency = 2，即使 p3 还在途，等待者也应立刻被唤醒放行
        assert!(route.update(
            Some(RateLimit {
                max_concurrency: Some(2),
                ..Default::default()
            }),
            HashMap::new(),
        ));
        let p4 = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("扩容到 2 后排队者应立刻放行")
            .unwrap();
        drop(p3);
        drop(p4);
    }

    #[tokio::test]
    async fn live_update_from_disabled_to_enabled_and_cleared() {
        let card = Card {
            id: "c1".into(),
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::from_card_with_window(&card, Duration::from_secs(5)));
        assert!(!route.is_active());
        assert!(route.acquire("m1", 10).await.is_none());

        // 从无限制动态开启 min_interval_ms = 5000
        assert!(route.update(
            Some(RateLimit {
                min_interval_ms: Some(5000),
                ..Default::default()
            }),
            HashMap::new(),
        ));
        assert!(route.is_active());
        drop(route.acquire("m1", 10).await.unwrap());

        // 第 2 次进入 5 秒等待，随后清空全部限速 → 立刻返回 None 放行
        let route_bg = Arc::clone(&route);
        let waiter = tokio::spawn(async move {
            let t0 = Instant::now();
            let res = route_bg.acquire("m1", 10).await;
            (t0.elapsed(), res)
        });
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert!(route.update(None, HashMap::new()));
        assert!(!route.is_active());

        let (elapsed, res) = tokio::time::timeout(Duration::from_millis(300), waiter)
            .await
            .expect("清空限速后等待者应立刻放行")
            .unwrap();
        assert!(res.is_none());
        assert!(elapsed < Duration::from_millis(300), "elapsed={elapsed:?}");
    }

    #[tokio::test]
    async fn live_update_model_override_and_lazy_tpm_estimator() {
        let card = Card {
            id: "c1".into(),
            rate_limit: Some(RateLimit {
                min_interval_ms: Some(5000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let route = Arc::new(RouteRateLimiter::from_card_with_window(&card, Duration::from_secs(5)));
        drop(route.acquire("fast", 10).await.unwrap());

        // fast 正在卡级 5 秒间隔上等待；此时给 fast 单独覆写 min_interval_ms=1 → 应立刻脱离卡级间隔放行
        let route_bg = Arc::clone(&route);
        let waiter = tokio::spawn(async move {
            let t0 = Instant::now();
            let p = route_bg.acquire("fast", 10).await.unwrap();
            (t0.elapsed(), p)
        });
        tokio::time::sleep(Duration::from_millis(35)).await;

        let mut models = HashMap::new();
        models.insert(
            "fast".into(),
            RateLimit {
                min_interval_ms: Some(1),
                ..Default::default()
            },
        );
        assert!(route.update(card.rate_limit.clone(), models));

        let (elapsed, _p) = tokio::time::timeout(Duration::from_millis(300), waiter)
            .await
            .expect("为模型新增放宽覆写后应立刻唤醒")
            .unwrap();
        assert!(elapsed < Duration::from_millis(300), "elapsed={elapsed:?}");

        // 验证懒估算：无 TPM 时不调用 estimator；动态启用 TPM 后立即调用 estimator
        let calls = Arc::new(AtomicUsize::new(0));
        let c1 = Arc::clone(&calls);
        let _ = route
            .acquire_with_estimator("fast", || {
                c1.fetch_add(1, Ordering::SeqCst);
                60
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let mut tpm_models = HashMap::new();
        tpm_models.insert(
            "fast".into(),
            RateLimit {
                tpm: Some(100),
                ..Default::default()
            },
        );
        assert!(route.update(None, tpm_models));
        let c2 = Arc::clone(&calls);
        let _p1 = route
            .acquire_with_estimator("fast", || {
                c2.fetch_add(1, Ordering::SeqCst);
                60
            })
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
