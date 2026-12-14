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
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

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
    req_times: VecDeque<Instant>,
    token_entries: VecDeque<TpmEntry>,
    last_dispatch: Option<Instant>,
    next_entry_id: u64,
    next_waiter_id: u64,
    /// 等待 pacing 窗口的 FIFO 队列；仅队首允许争抢窗口，避免惊群和后到小请求插队饿死大请求。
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

/// 单个限速桶（用于模型卡级或单个模型代号级）。
pub struct CardRateLimiter {
    cfg: RateLimit,
    window_dur: Duration,
    semaphore: Option<Arc<Semaphore>>,
    window: Mutex<WindowState>,
}

/// 单个限速桶的放行许可；持有期间占用并发槽位，Drop 时自动归还。
pub struct RateLimitPermit {
    limiter: Arc<CardRateLimiter>,
    _concurrency_permit: Option<OwnedSemaphorePermit>,
    tpm_entry_id: Option<u64>,
    waited_ms: u64,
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

impl CardRateLimiter {
    /// 按配置构建限速桶；全空时返回 None（热路径零开销）。
    pub fn new(cfg: RateLimit) -> Option<Arc<Self>> {
        Self::with_window(cfg, DEFAULT_WINDOW)
    }

    fn with_window(cfg: RateLimit, window_dur: Duration) -> Option<Arc<Self>> {
        if LimitMask::from_config(&cfg).is_empty() {
            return None;
        }
        let semaphore = cfg
            .max_concurrency
            .filter(|&n| n > 0)
            .map(|n| Arc::new(Semaphore::new(n as usize)));
        Some(Arc::new(Self {
            cfg,
            window_dur,
            semaphore,
            window: Mutex::new(WindowState::default()),
        }))
    }

    /// 获取全部已配置维度的放行许可。
    pub async fn acquire(self: &Arc<Self>, estimated_tokens: u64) -> RateLimitPermit {
        let mask = LimitMask::from_config(&self.cfg);
        self.acquire_masked(estimated_tokens, mask).await
    }

    fn effective_pacing(&self, mask: LimitMask) -> (Option<Duration>, Option<u32>, Option<u64>) {
        let min_interval = if mask.min_interval_ms {
            self.cfg.min_interval_ms.filter(|&n| n > 0).map(Duration::from_millis)
        } else {
            None
        };
        let rpm_limit = if mask.rpm {
            self.cfg.rpm.filter(|&n| n > 0)
        } else {
            None
        };
        let tpm_limit = if mask.tpm {
            self.cfg.tpm.filter(|&n| n > 0)
        } else {
            None
        };
        (min_interval, rpm_limit, tpm_limit)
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
        let (min_interval, rpm_limit, tpm_limit) = self.effective_pacing(mask);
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

    /// 在已持有 `window` 锁且确认可立即放行后，原子写入 RPM/TPM/min_interval 记账。
    fn commit_window_locked(
        &self,
        state: &mut WindowState,
        now: Instant,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> Option<u64> {
        let (min_interval, rpm_limit, tpm_limit) = self.effective_pacing(mask);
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

    async fn acquire_concurrency_permit(
        &self,
        mask: LimitMask,
        had_wait: &mut bool,
    ) -> Option<OwnedSemaphorePermit> {
        if !mask.max_concurrency {
            return None;
        }
        let sem = self.semaphore.as_ref()?;
        match sem.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                *had_wait = true;
                Some(
                    sem.clone()
                        .acquire_owned()
                        .await
                        .expect("rate limiter semaphore closed"),
                )
            }
        }
    }

    /// 仅按 `mask` 中启用的维度按 FIFO 顺序排队等待并返回放行许可。
    /// 取消安全且无空占：等待 pacing 窗口期间不霸占并发槽位，且只在真正放行瞬间提交窗口记账。
    pub async fn acquire_masked(
        self: &Arc<Self>,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> RateLimitPermit {
        let start = Instant::now();
        let mut had_wait = false;
        let needs_pacing = mask.rpm || mask.tpm || mask.min_interval_ms;

        if !needs_pacing {
            let concurrency_permit = self.acquire_concurrency_permit(mask, &mut had_wait).await;
            return RateLimitPermit {
                limiter: Arc::clone(self),
                _concurrency_permit: concurrency_permit,
                tpm_entry_id: None,
                waited_ms: if had_wait { start.elapsed().as_millis() as u64 } else { 0 },
            };
        }

        enum Step {
            Ready(RateLimitPermit, Option<Arc<Notify>>),
            NeedConcurrency,
            WaitTurn(Arc<Notify>),
            SleepWindow(Duration, Arc<Notify>),
        }

        let mut held_concurrency: Option<OwnedSemaphorePermit> = None;
        let mut my_notify: Option<Arc<Notify>> = None;
        let mut guard: Option<WaiterGuard> = None;

        loop {
            let step = {
                let mut state = self.window.lock().unwrap_or_else(|e| e.into_inner());
                let blocked_by_queue = match guard.as_ref().and_then(|g| g.ticket) {
                    Some(t) => !state.is_front(t),
                    None => !state.waiters.is_empty(),
                };

                if blocked_by_queue {
                    had_wait = true;
                    let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                    if guard.is_none() {
                        let ticket = state.enqueue_waiter(Arc::clone(notify));
                        guard = Some(WaiterGuard::new(Arc::clone(self), ticket));
                    }
                    Step::WaitTurn(Arc::clone(notify))
                } else {
                    let now = Instant::now();
                    let w = self.compute_wait_locked(&mut state, now, estimated_tokens, mask);
                    if w.is_zero() {
                        if held_concurrency.is_none()
                            && mask.max_concurrency
                            && let Some(sem) = &self.semaphore
                            && let Ok(p) = sem.clone().try_acquire_owned()
                        {
                            held_concurrency = Some(p);
                        }
                        let has_conc =
                            held_concurrency.is_some() || !mask.max_concurrency || self.semaphore.is_none();
                        if has_conc {
                            let tpm_id = self.commit_window_locked(&mut state, now, estimated_tokens, mask);
                            let next_front = guard.as_mut().and_then(|g| g.leave_locked(&mut state));
                            let permit = RateLimitPermit {
                                limiter: Arc::clone(self),
                                _concurrency_permit: held_concurrency.take(),
                                tpm_entry_id: tpm_id,
                                waited_ms: if had_wait { start.elapsed().as_millis() as u64 } else { 0 },
                            };
                            Step::Ready(permit, next_front)
                        } else {
                            Step::NeedConcurrency
                        }
                    } else {
                        had_wait = true;
                        let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                        if guard.is_none() {
                            let ticket = state.enqueue_waiter(Arc::clone(notify));
                            guard = Some(WaiterGuard::new(Arc::clone(self), ticket));
                        }
                        Step::SleepWindow(w, Arc::clone(notify))
                    }
                }
            };

            match step {
                Step::Ready(permit, next_front) => {
                    if let Some(n) = next_front {
                        n.notify_one();
                    }
                    return permit;
                }
                Step::NeedConcurrency => {
                    // 窗口已就绪但并发槽位满，异步等待并发槽位后再重检窗口（期间未提交任何配额）
                    held_concurrency = self.acquire_concurrency_permit(mask, &mut had_wait).await;
                }
                Step::WaitTurn(notify) => {
                    // 非队首时不空占并发槽位，静待前序等待者完成后精准唤醒
                    held_concurrency = None;
                    notify.notified().await;
                }
                Step::SleepWindow(wait, notify) => {
                    // 等待窗口前释放并发槽位，避免等待期间空占并发
                    held_concurrency = None;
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

/// 一条网关路由（一张模型卡）的组合限速器：管理卡级共享桶 + 各模型代号独立覆盖桶。
pub struct RouteRateLimiter {
    card: Option<(Arc<CardRateLimiter>, LimitMask)>,
    models: HashMap<String, (Arc<CardRateLimiter>, LimitMask)>,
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
    /// 按模型卡及其 `model_list` 构建路由限速器；卡级与全部模型都未配置限速时返回 None。
    pub fn new(card: &Card) -> Option<Self> {
        Self::with_window(card, DEFAULT_WINDOW)
    }

    fn with_window(card: &Card, window_dur: Duration) -> Option<Self> {
        let card_lim = card.rate_limit.clone().and_then(|cfg| {
            let mask = LimitMask::from_config(&cfg);
            CardRateLimiter::with_window(cfg, window_dur).map(|lim| (lim, mask))
        });

        let mut models = HashMap::new();
        for m in &card.model_list {
            if let Some(cfg) = m.rate_limit.clone() {
                let mask = LimitMask::from_config(&cfg);
                if let Some(lim) = CardRateLimiter::with_window(cfg, window_dur) {
                    models.insert(m.id.clone(), (lim, mask));
                }
            }
        }

        if card_lim.is_none() && models.is_empty() {
            return None;
        }
        Some(Self { card: card_lim, models })
    }

    /// 指定上游模型是否生效 TPM 限制（未生效时无需遍历请求体估算 token）。
    pub fn has_tpm_for(&self, model: &str) -> bool {
        if let Some((_, m_mask)) = self.models.get(model)
            && m_mask.tpm
        {
            return true;
        }
        self.card.as_ref().is_some_and(|(_, c_mask)| c_mask.tpm)
    }

    /// 联合等待「模型级独立维度 + 卡级未覆盖维度」放行许可：
    /// - 等待 pacing 窗口期间不占用并发槽位，且绝不提前向模型桶扣配额（彻底消除取消泄漏与窗口击穿）；
    /// - 仅在两层窗口同时满足 `wait == 0` 且拿到所需并发槽位时，按固定锁序（先模型桶后卡级桶）原子记账。
    pub async fn acquire(&self, model: &str, estimated_tokens: u64) -> Option<CombinedPermit> {
        let model_entry = self.models.get(model);
        match (model_entry, &self.card) {
            (None, None) => None,
            (None, Some((c_lim, c_mask))) => {
                let c_permit = c_lim.acquire_masked(estimated_tokens, *c_mask).await;
                let waited = c_permit.waited_ms();
                Some(CombinedPermit {
                    model: None,
                    card: Some(c_permit),
                    waited_ms: waited,
                })
            }
            (Some((m_lim, m_mask)), None) => {
                let m_permit = m_lim.acquire_masked(estimated_tokens, *m_mask).await;
                let waited = m_permit.waited_ms();
                Some(CombinedPermit {
                    model: Some(m_permit),
                    card: None,
                    waited_ms: waited,
                })
            }
            (Some((m_lim, m_mask)), Some((c_lim, c_mask))) => {
                let rem_card = c_mask.without(*m_mask);
                if rem_card.is_empty() {
                    let m_permit = m_lim.acquire_masked(estimated_tokens, *m_mask).await;
                    let waited = m_permit.waited_ms();
                    return Some(CombinedPermit {
                        model: Some(m_permit),
                        card: None,
                        waited_ms: waited,
                    });
                }

                let m_needs_pacing = m_mask.rpm || m_mask.tpm || m_mask.min_interval_ms;
                let c_needs_pacing = rem_card.rpm || rem_card.tpm || rem_card.min_interval_ms;
                let start = Instant::now();
                let mut had_wait = false;

                if !m_needs_pacing && !c_needs_pacing {
                    let m_conc = m_lim.acquire_concurrency_permit(*m_mask, &mut had_wait).await;
                    let c_conc = c_lim.acquire_concurrency_permit(rem_card, &mut had_wait).await;
                    let waited_ms = if had_wait { start.elapsed().as_millis() as u64 } else { 0 };
                    return Some(CombinedPermit {
                        model: Some(RateLimitPermit {
                            limiter: Arc::clone(m_lim),
                            _concurrency_permit: m_conc,
                            tpm_entry_id: None,
                            waited_ms,
                        }),
                        card: Some(RateLimitPermit {
                            limiter: Arc::clone(c_lim),
                            _concurrency_permit: c_conc,
                            tpm_entry_id: None,
                            waited_ms,
                        }),
                        waited_ms,
                    });
                }

                enum DualStep {
                    Ready(CombinedPermit, Option<Arc<Notify>>, Option<Arc<Notify>>),
                    NeedConcurrency,
                    WaitTurn(Arc<Notify>),
                    SleepWindow(Duration, Arc<Notify>),
                }

                let mut m_conc: Option<OwnedSemaphorePermit> = None;
                let mut c_conc: Option<OwnedSemaphorePermit> = None;
                let mut my_notify: Option<Arc<Notify>> = None;
                let mut m_guard: Option<WaiterGuard> = None;
                let mut c_guard: Option<WaiterGuard> = None;

                loop {
                    // 固定锁序：始终先锁模型桶、再锁卡级桶，两层入队顺序严格一致，数学上杜绝死锁。
                    let step = {
                        let mut m_state = m_lim.window.lock().unwrap_or_else(|e| e.into_inner());
                        let mut c_state = c_lim.window.lock().unwrap_or_else(|e| e.into_inner());

                        let m_blocked = m_needs_pacing
                            && match m_guard.as_ref().and_then(|g| g.ticket) {
                                Some(t) => !m_state.is_front(t),
                                None => !m_state.waiters.is_empty(),
                            };
                        let c_blocked = c_needs_pacing
                            && match c_guard.as_ref().and_then(|g| g.ticket) {
                                Some(t) => !c_state.is_front(t),
                                None => !c_state.waiters.is_empty(),
                            };

                        if m_blocked || c_blocked {
                            had_wait = true;
                            let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                            if m_needs_pacing && m_guard.is_none() {
                                let t = m_state.enqueue_waiter(Arc::clone(notify));
                                m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                            }
                            if c_needs_pacing && c_guard.is_none() {
                                let t = c_state.enqueue_waiter(Arc::clone(notify));
                                c_guard = Some(WaiterGuard::new(Arc::clone(c_lim), t));
                            }
                            DualStep::WaitTurn(Arc::clone(notify))
                        } else {
                            let now = Instant::now();
                            let w_m = if m_needs_pacing {
                                m_lim.compute_wait_locked(&mut m_state, now, estimated_tokens, *m_mask)
                            } else {
                                Duration::ZERO
                            };
                            let w_c = if c_needs_pacing {
                                c_lim.compute_wait_locked(&mut c_state, now, estimated_tokens, rem_card)
                            } else {
                                Duration::ZERO
                            };
                            let max_w = w_m.max(w_c);
                            if max_w.is_zero() {
                                if m_conc.is_none()
                                    && m_mask.max_concurrency
                                    && let Some(sem) = &m_lim.semaphore
                                    && let Ok(p) = sem.clone().try_acquire_owned()
                                {
                                    m_conc = Some(p);
                                }
                                if c_conc.is_none()
                                    && rem_card.max_concurrency
                                    && let Some(sem) = &c_lim.semaphore
                                    && let Ok(p) = sem.clone().try_acquire_owned()
                                {
                                    c_conc = Some(p);
                                }
                                let has_m =
                                    m_conc.is_some() || !m_mask.max_concurrency || m_lim.semaphore.is_none();
                                let has_c =
                                    c_conc.is_some() || !rem_card.max_concurrency || c_lim.semaphore.is_none();
                                if has_m && has_c {
                                    let m_tpm =
                                        m_lim.commit_window_locked(&mut m_state, now, estimated_tokens, *m_mask);
                                    let c_tpm =
                                        c_lim.commit_window_locked(&mut c_state, now, estimated_tokens, rem_card);
                                    let next_m = m_guard.as_mut().and_then(|g| g.leave_locked(&mut m_state));
                                    let next_c = c_guard.as_mut().and_then(|g| g.leave_locked(&mut c_state));
                                    let waited_ms = if had_wait { start.elapsed().as_millis() as u64 } else { 0 };
                                    let permit = CombinedPermit {
                                        model: Some(RateLimitPermit {
                                            limiter: Arc::clone(m_lim),
                                            _concurrency_permit: m_conc.take(),
                                            tpm_entry_id: m_tpm,
                                            waited_ms,
                                        }),
                                        card: Some(RateLimitPermit {
                                            limiter: Arc::clone(c_lim),
                                            _concurrency_permit: c_conc.take(),
                                            tpm_entry_id: c_tpm,
                                            waited_ms,
                                        }),
                                        waited_ms,
                                    };
                                    DualStep::Ready(permit, next_m, next_c)
                                } else {
                                    DualStep::NeedConcurrency
                                }
                            } else {
                                had_wait = true;
                                let notify = my_notify.get_or_insert_with(|| Arc::new(Notify::new()));
                                if m_needs_pacing && m_guard.is_none() {
                                    let t = m_state.enqueue_waiter(Arc::clone(notify));
                                    m_guard = Some(WaiterGuard::new(Arc::clone(m_lim), t));
                                }
                                if c_needs_pacing && c_guard.is_none() {
                                    let t = c_state.enqueue_waiter(Arc::clone(notify));
                                    c_guard = Some(WaiterGuard::new(Arc::clone(c_lim), t));
                                }
                                DualStep::SleepWindow(max_w, Arc::clone(notify))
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
                            return Some(permit);
                        }
                        DualStep::NeedConcurrency => {
                            // 两层窗口都就绪，仅需等待未拿到的并发槽位（按先模型后卡级顺序）
                            if m_conc.is_none() && m_mask.max_concurrency {
                                m_conc = m_lim.acquire_concurrency_permit(*m_mask, &mut had_wait).await;
                            }
                            if c_conc.is_none() && rem_card.max_concurrency {
                                c_conc = c_lim.acquire_concurrency_permit(rem_card, &mut had_wait).await;
                            }
                        }
                        DualStep::WaitTurn(notify) => {
                            // 非队首时释放并发槽位，静待前序请求完成精准唤醒
                            c_conc = None;
                            m_conc = None;
                            notify.notified().await;
                        }
                        DualStep::SleepWindow(wait, notify) => {
                            // 窗口未就绪时释放并发槽位，绝不空占
                            c_conc = None;
                            m_conc = None;
                            tokio::select! {
                                _ = tokio::time::sleep(wait) => {}
                                _ = notify.notified() => {}
                            }
                        }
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
}
