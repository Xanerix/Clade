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
}

/// 单个限速桶（用于模型卡级或单个模型代号级）。
pub struct CardRateLimiter {
    cfg: RateLimit,
    window_dur: Duration,
    semaphore: Option<Arc<Semaphore>>,
    /// 保证多个并发请求按 FIFO 依次等待下一个可用发送时间点，避免惊群与饥饿；
    /// 客户端断连取消 future 时自动释放锁。
    pacing_queue: tokio::sync::Mutex<()>,
    window: Mutex<WindowState>,
    /// 当在途请求完成并下调实际 TPM 用量时，提前唤醒正在等待 TPM 窗口的队头请求。
    notify: Notify,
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
    /// 若真实用量低于估算值，会立即唤醒正在等待 TPM 窗口的后续请求。
    pub fn settle_tokens(&mut self, actual_tokens: u64) {
        let Some(id) = self.tpm_entry_id.take() else {
            return;
        };
        let reduced = {
            let mut state = self.limiter.window.lock().unwrap();
            if let Some(entry) = state.token_entries.iter_mut().find(|e| e.id == id) {
                let prev = entry.tokens;
                entry.tokens = actual_tokens;
                actual_tokens < prev
            } else {
                false
            }
        };
        if reduced {
            self.limiter.notify.notify_waiters();
        }
    }

    /// 请求在发往上游前失败（或连不上上游）时，释放本次预估的 TPM 占用并唤醒等待者。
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
            pacing_queue: tokio::sync::Mutex::new(()),
            window: Mutex::new(WindowState::default()),
            notify: Notify::new(),
        }))
    }

    /// 获取全部已配置维度的放行许可。
    pub async fn acquire(self: &Arc<Self>, estimated_tokens: u64) -> RateLimitPermit {
        let mask = LimitMask::from_config(&self.cfg);
        self.acquire_masked(estimated_tokens, mask).await
    }

    /// 仅按 `mask` 中启用的维度排队等待并返回放行许可。
    /// 本方法取消安全：客户端断连 drop future 时，并发许可与排队锁会自动释放，且不会提前消耗 RPM/TPM 配额。
    pub async fn acquire_masked(
        self: &Arc<Self>,
        estimated_tokens: u64,
        mask: LimitMask,
    ) -> RateLimitPermit {
        let start = Instant::now();
        let mut had_wait = false;

        // 1. 先排队获取并发槽位（FIFO，取消安全）
        let concurrency_permit = if mask.max_concurrency {
            match &self.semaphore {
                Some(sem) => {
                    let permit = match sem.clone().try_acquire_owned() {
                        Ok(p) => p,
                        Err(_) => {
                            had_wait = true;
                            sem.clone()
                                .acquire_owned()
                                .await
                                .expect("rate limiter semaphore closed")
                        }
                    };
                    Some(permit)
                }
                None => None,
            }
        } else {
            None
        };

        let needs_pacing = mask.rpm || mask.tpm || mask.min_interval_ms;

        let mut tpm_entry_id = None;
        if needs_pacing {
            // 2. 按 FIFO 顺序逐个等待并抢占下一个放行时间点
            let _queue_guard = match self.pacing_queue.try_lock() {
                Ok(g) => g,
                Err(_) => {
                    had_wait = true;
                    self.pacing_queue.lock().await
                }
            };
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

            loop {
                let notified = self.notify.notified();
                tokio::pin!(notified);

                let wait = {
                    let mut state = self.window.lock().unwrap();
                    let now = Instant::now();
                    self.prune_locked(&mut state, now);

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

                    if let Some(tpm) = tpm_limit
                        && !state.token_entries.is_empty()
                    {
                        let used: u64 = state
                            .token_entries
                            .iter()
                            .fold(0u64, |acc, e| acc.saturating_add(e.tokens));
                        if used.saturating_add(estimated_tokens) > tpm {
                            // 需要释放的 token 量；如果单次请求本身就大于整分钟上限，
                            // 则等到窗口内所有前置请求都过期后立刻放行，避免永久死锁。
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

                    if wait.is_zero() {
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
                            tpm_entry_id = Some(id);
                        }
                        Duration::ZERO
                    } else {
                        had_wait = true;
                        // 在释放 window 锁前注册通知器，杜绝释放锁后错过 settle_tokens 的唤醒
                        notified.as_mut().enable();
                        wait
                    }
                };

                if wait.is_zero() {
                    break;
                }

                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = &mut notified => {}
                }
            }
        }

        RateLimitPermit {
            limiter: Arc::clone(self),
            _concurrency_permit: concurrency_permit,
            tpm_entry_id,
            waited_ms: if had_wait { start.elapsed().as_millis() as u64 } else { 0 },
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

    /// 按「模型级独立维度 -> 卡级未覆盖维度」顺序获取放行许可；若该模型无任何生效限制则返回 None。
    pub async fn acquire(&self, model: &str, estimated_tokens: u64) -> Option<CombinedPermit> {
        if let Some((m_lim, m_mask)) = self.models.get(model) {
            let m_permit = m_lim.acquire_masked(estimated_tokens, *m_mask).await;
            let mut waited = m_permit.waited_ms();
            let c_permit = if let Some((c_lim, c_mask)) = &self.card {
                let rem = c_mask.without(*m_mask);
                if !rem.is_empty() {
                    let p = c_lim.acquire_masked(estimated_tokens, rem).await;
                    waited = waited.saturating_add(p.waited_ms());
                    Some(p)
                } else {
                    None
                }
            } else {
                None
            };
            return Some(CombinedPermit {
                model: Some(m_permit),
                card: c_permit,
                waited_ms: waited,
            });
        }

        if let Some((c_lim, c_mask)) = &self.card {
            let c_permit = c_lim.acquire_masked(estimated_tokens, *c_mask).await;
            let waited = c_permit.waited_ms();
            return Some(CombinedPermit {
                model: None,
                card: Some(c_permit),
                waited_ms: waited,
            });
        }

        None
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
                for ch in s.chars() {
                    if ch.is_ascii() {
                        *ascii += 1;
                    } else {
                        *non_ascii += 1;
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
}
