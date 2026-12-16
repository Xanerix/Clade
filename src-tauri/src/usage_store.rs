//! 本地 Token 用量记录与统计模块（不依赖 tauri，clade.exe 与 clade-gui 共用）。
//!
//! 数据存储于 `~/.clade/usage.db`（SQLite WAL 模式），支持多进程并发写入（多个 `clade.exe` 网关
//! 实例同时写明细，GUI 同步会话 JSONL 日志并查询汇总）。
//!
//! 采集采用混合模式：
//! - `gateway`：聚合网关实时写入（精准记录 profile / card / model / 协议 / 状态码 / 延迟 / token / 是否分类器）；
//! - `session`：增量扫描 `~/.claude/projects` 与各 profile 独立 `projects/` 下的 Claude Code 会话 JSONL，
//!   补齐官方账号、第三方直连与历史记录；对已由网关记录的聚合请求通过 `message_id` / `(timestamp, model, tokens)` 去重。

use crate::core;
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DB_FILENAME: &str = "usage.db";
const TAIL_FINGERPRINT_BYTES: usize = 512;

/// 单条用量写入负载（网关或会话解析器构造）
#[derive(Debug, Clone)]
pub struct RecordInput {
    pub id: String,
    pub source: String,
    pub created_at: i64,
    pub profile: String,
    pub card_id: String,
    pub card_name: String,
    pub model: String,
    pub protocol: String,
    pub project: String,
    pub session_id: String,
    pub message_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub status_code: u16,
    pub latency_ms: u64,
    pub first_token_ms: Option<u64>,
    pub is_streaming: bool,
    pub is_classifier: bool,
    pub error_message: Option<String>,
}

/// 模型单价（USD / 1M tokens）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelPrice {
    pub model_id: String,
    pub display_name: String,
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cache_read_per_million: f64,
    pub cache_creation_per_million: f64,
    pub is_custom: bool,
}

/// 查询筛选条件
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageFilter {
    /// 起始毫秒时间戳（含）
    pub start_ms: Option<i64>,
    /// 结束毫秒时间戳（不含）
    pub end_ms: Option<i64>,
    pub profile: Option<String>,
    pub card_id: Option<String>,
    pub model: Option<String>,
    pub source: Option<String>,
    /// 是否包含 auto 模式分类器请求（默认 true）
    pub include_classifier: Option<bool>,
    /// 仅查看失败请求（status_code >= 400）
    pub only_errors: Option<bool>,
    /// 模糊搜索（模型 / profile / 卡 / 项目 / 错误信息）
    pub search: Option<String>,
}

/// 总览指标
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageOverview {
    pub total_requests: u64,
    pub success_requests: u64,
    pub error_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_rate: f64,
    pub total_cost_usd: f64,
    pub avg_latency_ms: u64,
}

/// 时间趋势桶（按天或按小时）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTrendPoint {
    pub bucket: String,
    pub requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_rate: f64,
    pub cost_usd: f64,
}

/// 分组排行行（按模型 / 模型卡 / 环境 / 项目）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageBreakdownRow {
    pub key: String,
    pub label: String,
    pub requests: u64,
    pub error_requests: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub cache_hit_rate: f64,
    pub cost_usd: f64,
    pub avg_latency_ms: u64,
    pub share: f64,
}

/// 面板聚合响应
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageDashboard {
    pub overview: UsageOverview,
    pub granularity: String,
    pub trend: Vec<UsageTrendPoint>,
    pub by_model: Vec<UsageBreakdownRow>,
    pub by_card: Vec<UsageBreakdownRow>,
    pub by_profile: Vec<UsageBreakdownRow>,
    pub by_project: Vec<UsageBreakdownRow>,
    pub available_profiles: Vec<String>,
    pub available_cards: Vec<(String, String)>,
    pub available_models: Vec<String>,
}

/// 明细记录行
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLogRow {
    pub id: String,
    pub source: String,
    pub created_at: i64,
    pub profile: String,
    pub card_id: String,
    pub card_name: String,
    pub model: String,
    pub protocol: String,
    pub project: String,
    pub session_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub total_tokens: u64,
    pub cost_usd: f64,
    pub status_code: u16,
    pub latency_ms: u64,
    pub first_token_ms: Option<u64>,
    pub is_streaming: bool,
    pub is_classifier: bool,
    pub error_message: Option<String>,
}

/// 分页明细结果
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLogsPage {
    pub total: u64,
    pub items: Vec<UsageLogRow>,
}

/// 会话日志增量同步结果
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSummary {
    pub files_scanned: u32,
    pub imported: u32,
    pub skipped: u32,
    pub errors: Vec<String>,
}

// ---------- 内置模型单价表（USD / 1M tokens） ----------

struct BuiltinPrice {
    id: &'static str,
    name: &'static str,
    input: f64,
    output: f64,
    cache_read: f64,
    cache_creation: f64,
}

const BUILTIN_PRICES: &[BuiltinPrice] = &[
    // 2026-12-15 核对：标准文本短上下文、短时缓存写入；未再列价的旧型号沿用历史值。
    // Claude：https://platform.claude.com/docs/en/about-claude/pricing
    BuiltinPrice { id: "claude-mythos-5-2", name: "Claude Mythos 5.2", input: 8.0, output: 40.0, cache_read: 0.20, cache_creation: 10.0 },
    BuiltinPrice { id: "claude-mythos-5-1", name: "Claude Mythos 5.1", input: 10.0, output: 50.0, cache_read: 0.25, cache_creation: 12.5 },
    BuiltinPrice { id: "claude-mythos-5", name: "Claude Mythos 5", input: 10.0, output: 50.0, cache_read: 1.0, cache_creation: 12.5 },
    BuiltinPrice { id: "claude-fable-5-2", name: "Claude Fable 5.2", input: 8.0, output: 40.0, cache_read: 0.20, cache_creation: 10.0 },
    BuiltinPrice { id: "claude-fable-5-1", name: "Claude Fable 5.1", input: 10.0, output: 50.0, cache_read: 0.25, cache_creation: 12.5 },
    BuiltinPrice { id: "claude-fable-5", name: "Claude Fable 5", input: 10.0, output: 50.0, cache_read: 1.0, cache_creation: 12.5 },
    BuiltinPrice { id: "claude-opus-5-5", name: "Claude Opus 5.5", input: 4.0, output: 20.0, cache_read: 0.20, cache_creation: 5.0 },
    BuiltinPrice { id: "claude-opus-5", name: "Claude Opus 5", input: 5.0, output: 25.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "claude-opus-4-8", name: "Claude Opus 4.8", input: 5.0, output: 25.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "claude-opus-4-7", name: "Claude Opus 4.7", input: 5.0, output: 25.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "claude-opus-4-6", name: "Claude Opus 4.6", input: 5.0, output: 25.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "claude-opus-4-5", name: "Claude Opus 4.5", input: 5.0, output: 25.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "claude-opus-4-1", name: "Claude Opus 4.1", input: 15.0, output: 75.0, cache_read: 1.50, cache_creation: 18.75 },
    BuiltinPrice { id: "claude-opus-4", name: "Claude Opus 4", input: 15.0, output: 75.0, cache_read: 1.50, cache_creation: 18.75 },
    BuiltinPrice { id: "claude-sonnet-5-5", name: "Claude Sonnet 5.5", input: 2.0, output: 10.0, cache_read: 0.10, cache_creation: 2.5 },
    BuiltinPrice { id: "claude-sonnet-5", name: "Claude Sonnet 5", input: 2.0, output: 10.0, cache_read: 0.20, cache_creation: 2.5 },
    BuiltinPrice { id: "claude-sonnet-4-6", name: "Claude Sonnet 4.6", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.75 },
    BuiltinPrice { id: "claude-sonnet-4-5", name: "Claude Sonnet 4.5", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.75 },
    BuiltinPrice { id: "claude-sonnet-4", name: "Claude Sonnet 4", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.75 },
    BuiltinPrice { id: "claude-3-7-sonnet", name: "Claude 3.7 Sonnet", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.75 },
    BuiltinPrice { id: "claude-3-5-sonnet", name: "Claude 3.5 Sonnet", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.75 },
    BuiltinPrice { id: "claude-haiku-5-5", name: "Claude Haiku 5.5", input: 0.10, output: 0.50, cache_read: 0.01, cache_creation: 0.125 },
    BuiltinPrice { id: "claude-haiku-4-5", name: "Claude Haiku 4.5", input: 1.0, output: 5.0, cache_read: 0.10, cache_creation: 1.25 },
    BuiltinPrice { id: "claude-3-5-haiku", name: "Claude 3.5 Haiku", input: 0.80, output: 4.0, cache_read: 0.08, cache_creation: 1.0 },
    // OpenAI / Codex：https://developers.openai.com/api/docs/pricing
    BuiltinPrice { id: "gpt-6.3-astra", name: "GPT-6.3 Astra", input: 8.0, output: 40.0, cache_read: 0.40, cache_creation: 10.0 },
    BuiltinPrice { id: "gpt-6.2-astra", name: "GPT-6.2 Astra", input: 8.0, output: 40.0, cache_read: 0.40, cache_creation: 10.0 },
    BuiltinPrice { id: "gpt-6.2-sol", name: "GPT-6.2 Sol", input: 2.0, output: 10.0, cache_read: 0.10, cache_creation: 2.5 },
    BuiltinPrice { id: "gpt-6.1-sol", name: "GPT-6.1 Sol", input: 2.0, output: 10.0, cache_read: 0.10, cache_creation: 2.5 },
    BuiltinPrice { id: "gpt-6.1-terra", name: "GPT-6.1 Terra", input: 1.0, output: 5.0, cache_read: 0.05, cache_creation: 1.25 },
    BuiltinPrice { id: "gpt-6-astra", name: "GPT-6 Astra", input: 10.0, output: 50.0, cache_read: 1.0, cache_creation: 12.5 },
    BuiltinPrice { id: "gpt-6-sol", name: "GPT-6 Sol", input: 2.0, output: 10.0, cache_read: 0.20, cache_creation: 2.5 },
    BuiltinPrice { id: "gpt-6-luna", name: "GPT-6 Luna", input: 0.10, output: 0.50, cache_read: 0.01, cache_creation: 0.125 },
    BuiltinPrice { id: "gpt-5.6-sol", name: "GPT-5.6 Sol", input: 5.0, output: 30.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "gpt-5.6-cyber", name: "GPT-5.6 Cyber", input: 12.50, output: 75.0, cache_read: 1.25, cache_creation: 15.625 },
    BuiltinPrice { id: "gpt-5.6-terra", name: "GPT-5.6 Terra", input: 2.0, output: 12.0, cache_read: 0.20, cache_creation: 2.5 },
    BuiltinPrice { id: "gpt-5.6-luna", name: "GPT-5.6 Luna", input: 0.20, output: 1.20, cache_read: 0.02, cache_creation: 0.25 },
    BuiltinPrice { id: "gpt-5.6", name: "GPT-5.6", input: 5.0, output: 30.0, cache_read: 0.50, cache_creation: 6.25 },
    BuiltinPrice { id: "gpt-5.5-pro", name: "GPT-5.5 Pro", input: 30.0, output: 180.0, cache_read: 0.0, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.4-pro", name: "GPT-5.4 Pro", input: 30.0, output: 180.0, cache_read: 0.0, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.2-pro", name: "GPT-5.2 Pro", input: 21.0, output: 168.0, cache_read: 0.0, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5-pro", name: "GPT-5 Pro", input: 15.0, output: 120.0, cache_read: 0.0, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.5", name: "GPT-5.5", input: 5.0, output: 30.0, cache_read: 0.50, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.4-mini", name: "GPT-5.4 Mini", input: 0.75, output: 4.50, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.4-nano", name: "GPT-5.4 Nano", input: 0.20, output: 1.25, cache_read: 0.02, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.4", name: "GPT-5.4", input: 2.50, output: 15.0, cache_read: 0.25, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.3-codex", name: "GPT-5.3 Codex", input: 1.75, output: 14.0, cache_read: 0.175, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.2-codex", name: "GPT-5.2 Codex", input: 1.75, output: 14.0, cache_read: 0.175, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.2", name: "GPT-5.2", input: 1.75, output: 14.0, cache_read: 0.175, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.1-codex-mini", name: "GPT-5.1 Codex Mini", input: 0.25, output: 2.0, cache_read: 0.025, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.1-codex-max", name: "GPT-5.1 Codex Max", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.1-codex", name: "GPT-5.1 Codex", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5.1", name: "GPT-5.1", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5-codex", name: "GPT-5 Codex", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5-mini", name: "GPT-5 Mini", input: 0.25, output: 2.0, cache_read: 0.025, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5-nano", name: "GPT-5 Nano", input: 0.05, output: 0.40, cache_read: 0.005, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-5", name: "GPT-5", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "o3-mini", name: "OpenAI o3-mini", input: 1.10, output: 4.40, cache_read: 0.55, cache_creation: 0.0 },
    BuiltinPrice { id: "o3-pro", name: "OpenAI o3-pro", input: 20.0, output: 80.0, cache_read: 0.0, cache_creation: 0.0 },
    BuiltinPrice { id: "o4-mini", name: "OpenAI o4-mini", input: 1.10, output: 4.40, cache_read: 0.275, cache_creation: 0.0 },
    BuiltinPrice { id: "o3", name: "OpenAI o3", input: 2.0, output: 8.0, cache_read: 0.50, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-4.1-mini", name: "GPT-4.1 Mini", input: 0.40, output: 1.60, cache_read: 0.10, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-4.1-nano", name: "GPT-4.1 Nano", input: 0.10, output: 0.40, cache_read: 0.025, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-4.1", name: "GPT-4.1", input: 2.0, output: 8.0, cache_read: 0.50, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-4o-mini", name: "GPT-4o Mini", input: 0.15, output: 0.60, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gpt-4o", name: "GPT-4o", input: 2.50, output: 10.0, cache_read: 1.25, cache_creation: 0.0 },
    // Gemini：https://aistudio.google.com/docs/pricing
    // 3.8 / 3.6 Flash 优惠至 2026-12-31；Gemini 4 将从 2027-01-12 起对缓存写入计费。
    BuiltinPrice { id: "gemini-4-neon", name: "Gemini 4 Neon", input: 3.0, output: 15.0, cache_read: 0.15, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-4-argon", name: "Gemini 4 Argon", input: 4.0, output: 20.0, cache_read: 0.20, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-4-carbon", name: "Gemini 4 Carbon", input: 4.0, output: 20.0, cache_read: 0.20, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-4-hydrogen", name: "Gemini 4 Hydrogen", input: 1.50, output: 7.50, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.8-flash", name: "Gemini 3.8 Flash", input: 0.75, output: 3.75, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.7-flash", name: "Gemini 3.7 Flash", input: 0.75, output: 3.75, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.6-flash", name: "Gemini 3.6 Flash", input: 0.75, output: 3.75, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.5-flash-lite", name: "Gemini 3.5 Flash Lite", input: 0.30, output: 2.50, cache_read: 0.03, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.5-flash", name: "Gemini 3.5 Flash", input: 1.50, output: 9.0, cache_read: 0.15, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.1-pro", name: "Gemini 3.1 Pro", input: 2.0, output: 12.0, cache_read: 0.20, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3.1-flash-lite", name: "Gemini 3.1 Flash Lite", input: 0.25, output: 1.50, cache_read: 0.025, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3-pro", name: "Gemini 3 Pro", input: 2.0, output: 12.0, cache_read: 0.20, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-3-flash", name: "Gemini 3 Flash", input: 0.50, output: 3.0, cache_read: 0.05, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-2.5-pro", name: "Gemini 2.5 Pro", input: 1.25, output: 10.0, cache_read: 0.125, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-2.5-flash-lite", name: "Gemini 2.5 Flash Lite", input: 0.10, output: 0.40, cache_read: 0.01, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-2.5-flash", name: "Gemini 2.5 Flash", input: 0.30, output: 2.50, cache_read: 0.03, cache_creation: 0.0 },
    BuiltinPrice { id: "gemini-2.0-flash", name: "Gemini 2.0 Flash", input: 0.10, output: 0.40, cache_read: 0.025, cache_creation: 0.0 },
    // DeepSeek（高峰价）：https://api-docs.deepseek.com/quick_start/pricing/
    BuiltinPrice { id: "deepseek-v4-pro", name: "DeepSeek V4 Pro", input: 1.32, output: 3.96, cache_read: 0.044, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-v4.1-flash", name: "DeepSeek V4.1 Flash", input: 0.30, output: 1.20, cache_read: 0.006, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-v4-flash", name: "DeepSeek V4 Flash", input: 0.30, output: 1.20, cache_read: 0.006, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-flash", name: "DeepSeek Flash", input: 0.30, output: 1.20, cache_read: 0.006, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-reasoner", name: "DeepSeek Reasoner", input: 0.44, output: 1.32, cache_read: 0.014, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-chat", name: "DeepSeek Chat", input: 0.44, output: 1.32, cache_read: 0.014, cache_creation: 0.0 },
    BuiltinPrice { id: "deepseek-v3.2", name: "DeepSeek V3.2", input: 0.28, output: 0.42, cache_read: 0.028, cache_creation: 0.0 },
    // Kimi：https://platform.kimi.ai/
    BuiltinPrice { id: "kimi-k3.1-pro-highspeed", name: "Kimi K3.1 Pro Highspeed", input: 4.0, output: 20.0, cache_read: 0.20, cache_creation: 4.0 },
    BuiltinPrice { id: "kimi-k3.1-pro", name: "Kimi K3.1 Pro", input: 2.0, output: 10.0, cache_read: 0.20, cache_creation: 2.0 },
    BuiltinPrice { id: "kimi-k3", name: "Kimi K3", input: 3.0, output: 15.0, cache_read: 0.30, cache_creation: 3.0 },
    BuiltinPrice { id: "kimi-k2.6", name: "Kimi K2.6", input: 0.95, output: 4.0, cache_read: 0.16, cache_creation: 0.0 },
    BuiltinPrice { id: "kimi-k2.5", name: "Kimi K2.5", input: 0.60, output: 3.0, cache_read: 0.10, cache_creation: 0.0 },
    // GLM：https://docs.z.ai/guides/overview/pricing
    BuiltinPrice { id: "glm-5.4", name: "GLM-5.4", input: 1.40, output: 4.40, cache_read: 0.26, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5.3-flashx", name: "GLM-5.3 FlashX", input: 0.37, output: 1.25, cache_read: 0.075, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5.3-flash", name: "GLM-5.3 Flash", input: 0.15, output: 0.50, cache_read: 0.03, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5.3", name: "GLM-5.3", input: 1.40, output: 4.40, cache_read: 0.26, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5.2", name: "GLM-5.2", input: 1.40, output: 4.40, cache_read: 0.26, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5.1", name: "GLM-5.1", input: 1.40, output: 4.40, cache_read: 0.26, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-5", name: "GLM-5", input: 1.0, output: 3.20, cache_read: 0.20, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-4.7", name: "GLM-4.7", input: 0.60, output: 2.20, cache_read: 0.11, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-4.7-flashx", name: "GLM-4.7 FlashX", input: 0.07, output: 0.40, cache_read: 0.01, cache_creation: 0.0 },
    BuiltinPrice { id: "glm-4.7-flash", name: "GLM-4.7 Flash", input: 0.0, output: 0.0, cache_read: 0.0, cache_creation: 0.0 },
    // MiniMax：https://platform.minimax.io/docs/guides/pricing-paygo
    BuiltinPrice { id: "minimax-m4-highspeed", name: "MiniMax M4 Highspeed", input: 1.60, output: 6.20, cache_read: 0.10, cache_creation: 0.0 },
    BuiltinPrice { id: "minimax-m4", name: "MiniMax M4", input: 0.80, output: 3.10, cache_read: 0.05, cache_creation: 0.0 },
    BuiltinPrice { id: "minimax-m3.1-flash", name: "MiniMax M3.1 Flash", input: 0.15, output: 0.60, cache_read: 0.015, cache_creation: 0.0 },
    BuiltinPrice { id: "minimax-m3", name: "MiniMax M3", input: 0.30, output: 1.20, cache_read: 0.06, cache_creation: 0.0 },
    BuiltinPrice { id: "minimax-m2.7", name: "MiniMax M2.7", input: 0.30, output: 1.20, cache_read: 0.06, cache_creation: 0.375 },
    // Qwen 国际版：https://www.alibabacloud.com/help/en/model-studio/model-pricing（Max 缓存价沿用原估值）
    BuiltinPrice { id: "qwen4-max", name: "Qwen4 Max", input: 1.50, output: 4.50, cache_read: 0.075, cache_creation: 1.875 },
    BuiltinPrice { id: "qwen3.8-max", name: "Qwen3.8 Max", input: 2.0, output: 6.0, cache_read: 0.25, cache_creation: 2.50 },
    BuiltinPrice { id: "qwen3-coder-plus", name: "Qwen3 Coder Plus", input: 0.65, output: 3.25, cache_read: 0.13, cache_creation: 0.0 },
    BuiltinPrice { id: "doubao-seed-2-1-pro", name: "Doubao Seed 2.1 Pro", input: 0.84, output: 4.20, cache_read: 0.17, cache_creation: 0.0 },
];

// ---------- 数据库打开与建表 ----------

pub fn db_path() -> PathBuf {
    core::root().join(DB_FILENAME)
}

pub fn open_db() -> Result<Connection> {
    let path = db_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    open_db_at(&path)
}

pub fn open_db_at(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("打开用量数据库 {} 失败", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;",
    )?;
    init_schema(&conn)?;
    Ok(conn)
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage_records (
            id TEXT PRIMARY KEY,
            source TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            profile TEXT NOT NULL DEFAULT '',
            card_id TEXT NOT NULL DEFAULT '',
            card_name TEXT NOT NULL DEFAULT '',
            model TEXT NOT NULL DEFAULT '',
            protocol TEXT NOT NULL DEFAULT '',
            project TEXT NOT NULL DEFAULT '',
            session_id TEXT NOT NULL DEFAULT '',
            message_id TEXT NOT NULL DEFAULT '',
            input_tokens INTEGER NOT NULL DEFAULT 0,
            output_tokens INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens INTEGER NOT NULL DEFAULT 0,
            cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
            cache_creation_1h_tokens INTEGER NOT NULL DEFAULT 0,
            cost_usd REAL NOT NULL DEFAULT 0,
            status_code INTEGER NOT NULL DEFAULT 200,
            latency_ms INTEGER NOT NULL DEFAULT 0,
            first_token_ms INTEGER,
            is_streaming INTEGER NOT NULL DEFAULT 0,
            is_classifier INTEGER NOT NULL DEFAULT 0,
            error_message TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_usage_created_at ON usage_records(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_usage_profile ON usage_records(profile);
        CREATE INDEX IF NOT EXISTS idx_usage_card ON usage_records(card_id);
        CREATE INDEX IF NOT EXISTS idx_usage_model ON usage_records(model);
        CREATE INDEX IF NOT EXISTS idx_usage_message_id ON usage_records(message_id);
        CREATE INDEX IF NOT EXISTS idx_usage_source_time ON usage_records(source, created_at);

        CREATE TABLE IF NOT EXISTS model_pricing (
            model_id TEXT PRIMARY KEY,
            display_name TEXT NOT NULL,
            input_per_million REAL NOT NULL DEFAULT 0,
            output_per_million REAL NOT NULL DEFAULT 0,
            cache_read_per_million REAL NOT NULL DEFAULT 0,
            cache_creation_per_million REAL NOT NULL DEFAULT 0,
            is_custom INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS session_sync_cursor (
            file_path TEXT PRIMARY KEY,
            last_modified INTEGER NOT NULL,
            byte_offset INTEGER NOT NULL DEFAULT 0,
            tail_fingerprint TEXT NOT NULL DEFAULT '',
            last_synced_at INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    seed_builtin_prices(conn)?;
    Ok(())
}

fn seed_builtin_prices(conn: &Connection) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let mut changed = false;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO model_pricing
             (model_id, display_name, input_per_million, output_per_million, cache_read_per_million, cache_creation_per_million, is_custom)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)
             ON CONFLICT(model_id) DO UPDATE SET
                display_name = ?2, input_per_million = ?3, output_per_million = ?4,
                cache_read_per_million = ?5, cache_creation_per_million = ?6
             WHERE is_custom = 0 AND
                (display_name, input_per_million, output_per_million, cache_read_per_million, cache_creation_per_million)
                <> (?2, ?3, ?4, ?5, ?6)",
        )?;
        for p in BUILTIN_PRICES {
            changed |= stmt.execute(params![p.id, p.name, p.input, p.output, p.cache_read, p.cache_creation])? > 0;
        }
    }
    // 网关每次入库都会打开数据库。仅单价表变化时重算，价格和历史估算一起提交。
    if changed {
        recalculate_costs_in_tx(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

// ---------- 价格匹配与费用计算 ----------

/// 归一化模型名用于匹配价格表：
/// 1) 剥掉网关前缀 `cl-claude-<card>--` 与 `[1m]`
/// 2) 剥掉常见命名空间前缀（如 `anthropic/`、`openai/`、`google/`、`models/`）
/// 3) 小写化
pub fn normalize_model_for_pricing(raw: &str) -> String {
    let mut s = raw.trim().trim_end_matches("[1m]").to_ascii_lowercase();
    if let Some(rest) = s.strip_prefix("cl-claude-")
        && let Some((_, tail)) = rest.split_once("--")
    {
        s = tail.to_string();
    }
    if let Some((_, tail)) = s.rsplit_once('/') {
        s = tail.to_string();
    }
    s
}

/// 剥掉 effort 后缀（-low/-medium/-high/-xhigh/-minimal）、-preview、8 位或 ISO 日期后缀
fn strip_model_variant_suffix(model: &str) -> String {
    let mut s = model.to_string();
    loop {
        let before = s.clone();
        for suf in ["-xhigh", "-high", "-medium", "-low", "-minimal", "-preview", "-latest"] {
            if let Some(stripped) = s.strip_suffix(suf)
                && !stripped.is_empty()
            {
                s = stripped.to_string();
            }
        }
        // 剥掉 -YYYY-MM-DD
        if s.len() > 11 {
            let b = &s.as_bytes()[s.len() - 11..];
            if b[0] == b'-'
                && b[5] == b'-'
                && b[8] == b'-'
                && b[1..5].iter().all(u8::is_ascii_digit)
                && b[6..8].iter().all(u8::is_ascii_digit)
                && b[9..11].iter().all(u8::is_ascii_digit)
            {
                s.truncate(s.len() - 11);
            }
        }
        // 剥掉 -YYYYMMDD
        if s.len() > 9 {
            let b = &s.as_bytes()[s.len() - 9..];
            if b[0] == b'-' && b[1..9].iter().all(u8::is_ascii_digit) {
                s.truncate(s.len() - 9);
            }
        }
        if s == before {
            break;
        }
    }
    s
}

pub fn load_price_map(conn: &Connection) -> Result<HashMap<String, ModelPrice>> {
    let mut stmt = conn.prepare(
        "SELECT model_id, display_name, input_per_million, output_per_million,
                cache_read_per_million, cache_creation_per_million, is_custom
         FROM model_pricing ORDER BY is_custom ASC",
    )?;
    let mut map = HashMap::new();
    let rows = stmt.query_map([], |row| {
        Ok(ModelPrice {
            model_id: row.get(0)?,
            display_name: row.get(1)?,
            input_per_million: row.get(2)?,
            output_per_million: row.get(3)?,
            cache_read_per_million: row.get(4)?,
            cache_creation_per_million: row.get(5)?,
            is_custom: row.get::<_, i64>(6)? != 0,
        })
    })?;
    for r in rows {
        let p = r?;
        map.insert(p.model_id.to_ascii_lowercase(), p);
    }
    Ok(map)
}

pub fn lookup_price<'a>(prices: &'a HashMap<String, ModelPrice>, model: &str) -> Option<&'a ModelPrice> {
    let norm = normalize_model_for_pricing(model);
    if norm.is_empty() {
        return None;
    }
    if let Some(p) = prices.get(&norm) {
        return Some(p);
    }
    let stripped = strip_model_variant_suffix(&norm);
    if let Some(p) = prices.get(&stripped) {
        return Some(p);
    }
    // 最长前缀匹配（例如 claude-opus-4-6-xxx 匹配 claude-opus-4-6）
    prices
        .iter()
        .filter(|(k, _)| {
            stripped.starts_with(k.as_str())
                && stripped.as_bytes().get(k.len()).is_some_and(|b| matches!(b, b'-' | b'.' | b'_'))
        })
        .max_by_key(|(k, _)| k.len())
        .map(|(_, v)| v)
}

pub fn calculate_cost_usd(
    price: Option<&ModelPrice>,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    cache_creation_1h_tokens: u64,
) -> f64 {
    let Some(p) = price else {
        return 0.0;
    };
    const M: f64 = 1_000_000.0;
    let c1h = cache_creation_1h_tokens.min(cache_creation_tokens);
    let c5m = cache_creation_tokens - c1h;
    let input_cost = (input_tokens as f64) * p.input_per_million / M;
    let output_cost = (output_tokens as f64) * p.output_per_million / M;
    let cache_read_cost = (cache_read_tokens as f64) * p.cache_read_per_million / M;
    // Anthropic 1 小时缓存写入为 5 分钟档的 1.6 倍（2x / 1.25x）
    let cache_create_cost = ((c5m as f64) + (c1h as f64) * 1.6) * p.cache_creation_per_million / M;
    let total = input_cost + output_cost + cache_read_cost + cache_create_cost;
    if total.is_finite() && total > 0.0 { total } else { 0.0 }
}

// ---------- 实时写入（供聚合网关调用） ----------

/// 写入一条用量记录；用于网关实时入库，自动按模型单价表计算费用。
pub fn insert_record(conn: &Connection, rec: &RecordInput) -> Result<()> {
    let prices = load_price_map(conn)?;
    let price = lookup_price(&prices, &rec.model);
    let cost = calculate_cost_usd(
        price,
        rec.input_tokens,
        rec.output_tokens,
        rec.cache_read_tokens,
        rec.cache_creation_tokens,
        rec.cache_creation_1h_tokens,
    );
    conn.execute(
        "INSERT OR REPLACE INTO usage_records (
            id, source, created_at, profile, card_id, card_name, model, protocol, project,
            session_id, message_id, input_tokens, output_tokens, cache_read_tokens,
            cache_creation_tokens, cache_creation_1h_tokens, cost_usd, status_code,
            latency_ms, first_token_ms, is_streaming, is_classifier, error_message
        ) VALUES (
            ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
            ?10, ?11, ?12, ?13, ?14,
            ?15, ?16, ?17, ?18,
            ?19, ?20, ?21, ?22, ?23
        )",
        params![
            rec.id,
            rec.source,
            rec.created_at,
            rec.profile,
            rec.card_id,
            rec.card_name,
            rec.model,
            rec.protocol,
            rec.project,
            rec.session_id,
            rec.message_id,
            rec.input_tokens as i64,
            rec.output_tokens as i64,
            rec.cache_read_tokens as i64,
            rec.cache_creation_tokens as i64,
            rec.cache_creation_1h_tokens as i64,
            cost,
            rec.status_code as i64,
            rec.latency_ms as i64,
            rec.first_token_ms.map(|v| v as i64),
            if rec.is_streaming { 1 } else { 0 },
            if rec.is_classifier { 1 } else { 0 },
            rec.error_message,
        ],
    )?;
    Ok(())
}

/// 便捷写入（打开默认 `~/.clade/usage.db` 后写入；网关内部静默容错使用）。
pub fn record_gateway_usage(rec: RecordInput) -> Result<()> {
    let conn = open_db()?;
    insert_record(&conn, &rec)
}

/// 从 Anthropic JSON 响应对象中提取 `(message_id, input, output, cache_read, cache_creation, cache_creation_1h)`。
pub fn extract_anthropic_json_usage(v: &Value) -> Option<(String, u64, u64, u64, u64, u64)> {
    let u = v.get("usage")?;
    let msg_id = v.get("id").and_then(Value::as_str).unwrap_or("").to_string();
    let input = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_creation = extract_cache_creation_total(u);
    let cache_creation_1h = extract_cache_creation_1h(u);
    Some((msg_id, input, output, cache_read, cache_creation, cache_creation_1h))
}

fn extract_cache_creation_1h(u: &Value) -> u64 {
    u.get("cache_creation")
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn extract_cache_creation_total(u: &Value) -> u64 {
    let direct = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let c1h = extract_cache_creation_1h(u);
    let c5m = u
        .get("cache_creation")
        .and_then(|c| c.get("ephemeral_5m_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    direct.max(c1h + c5m)
}

fn compute_cache_hit_rate(input_tokens: u64, cache_read_tokens: u64, cache_creation_tokens: u64) -> f64 {
    let denom = input_tokens + cache_read_tokens + cache_creation_tokens;
    if denom > 0 {
        cache_read_tokens as f64 / denom as f64
    } else {
        0.0
    }
}

/// 增量解析 Anthropic SSE 字节流，提取 `message_start` 和 `message_delta` 里的 `message_id` 与 usage，
/// 以及 `event: error` 里的错误摘要。
#[derive(Debug, Default)]
pub struct AnthropicSseUsageTap {
    buf: Vec<u8>,
    pub message_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub saw_content: bool,
    pub error_message: Option<String>,
}

impl AnthropicSseUsageTap {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line = self.buf.drain(..=pos).collect::<Vec<u8>>();
            let s = String::from_utf8_lossy(&line);
            let trimmed = s.trim();
            if let Some(data) = trimmed.strip_prefix("data:") {
                let payload = data.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    self.consume_event(&v);
                }
            }
        }
    }

    pub fn finish(&mut self) {
        if !self.buf.is_empty() {
            let rest = std::mem::take(&mut self.buf);
            let s = String::from_utf8_lossy(&rest);
            if let Some(data) = s.trim().strip_prefix("data:")
                && let Ok(v) = serde_json::from_str::<Value>(data.trim())
            {
                self.consume_event(&v);
            }
        }
    }

    fn consume_event(&mut self, v: &Value) {
        let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "message_start" => {
                if let Some(msg) = v.get("message") {
                    if let Some(id) = msg.get("id").and_then(Value::as_str)
                        && !id.is_empty()
                    {
                        self.message_id = id.to_string();
                    }
                    if let Some(u) = msg.get("usage") {
                        self.merge_usage(u);
                    }
                }
            }
            "message_delta" => {
                if let Some(u) = v.get("usage") {
                    self.merge_usage(u);
                }
            }
            "content_block_delta" => {
                self.saw_content = true;
            }
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| v.pointer("/error/type").and_then(Value::as_str))
                    .unwrap_or("stream error");
                self.error_message = Some(msg.chars().take(500).collect());
            }
            _ => {}
        }
    }

    fn merge_usage(&mut self, u: &Value) {
        let input = u.get("input_tokens").and_then(Value::as_u64);
        let cached = u.get("cache_read_input_tokens").and_then(Value::as_u64);
        // Gemini 可能先报总输入，尾帧才补齐缓存明细。此时分别取最大值会重复计入缓存。
        if let (Some(n), Some(c)) = (input, cached)
            && c > self.cache_read_tokens
            && n.saturating_add(c) >= self.input_tokens.saturating_add(self.cache_read_tokens)
        {
            self.input_tokens = n;
        } else if let Some(n) = input {
            self.input_tokens = self.input_tokens.max(n);
        }
        if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = self.output_tokens.max(n);
        }
        if let Some(n) = cached {
            self.cache_read_tokens = self.cache_read_tokens.max(n);
        }
        let cc = extract_cache_creation_total(u);
        if cc > 0 {
            self.cache_creation_tokens = self.cache_creation_tokens.max(cc);
        }
        let c1h = extract_cache_creation_1h(u);
        if c1h > 0 {
            self.cache_creation_1h_tokens = self.cache_creation_1h_tokens.max(c1h);
        }
    }
}

// ---------- 会话 JSONL 增量扫描 ----------

/// 辅助归属解析器：用于共享 `projects` 场景下，为历史会话日志反推归属的卡与环境。
///
/// 规则（保守、可解释、不乱猜）：
/// 1. 先检查本机各 profile 的 `clade-gateway*.log`，按 `(时间戳 ±15s, 模型名)` 精确匹配历史上走过网关的请求，
///    直接还原当时的 `profile` + `card_id` + `card_name`。
/// 2. 未命中网关日志时，查看 `clade.json` 中有哪些卡的 `modelList` 包含该模型：
///    - 若只有唯一一张卡包含它，则归属到该卡；若该卡又只被唯一一个 profile 使用，则一并归属到该 profile。
///    - 若多张卡都包含它但都只被同一个 profile 使用，则归属到该 profile（卡留空或当且仅当唯一卡时填写）。
///    - 否则保持原默认（共享全局目录记为空/共享历史，不强行编造归属）。
#[derive(Debug, Default)]
pub struct AttributionResolver {
    card_names: HashMap<String, String>,
    /// 模型名（小写）-> 历史网关日志条目 `(timestamp_ms, profile, card_id)`
    gw_log_index: HashMap<String, Vec<(i64, String, String)>>,
    /// 模型名（小写）-> 声明了该模型的卡列表
    model_to_cards: HashMap<String, Vec<String>>,
    /// 卡 id -> 使用这张卡的 profile 列表
    card_to_profiles: HashMap<String, Vec<String>>,
}

impl AttributionResolver {
    pub fn from_store(store: &core::Store) -> Self {
        let mut r = Self::default();
        for c in &store.cards {
            let cname = if c.name.trim().is_empty() {
                c.id.clone()
            } else {
                c.name.trim().to_string()
            };
            r.card_names.insert(c.id.clone(), cname);
            for m in &c.model_list {
                let key = m.id.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    let list = r.model_to_cards.entry(key).or_default();
                    if !list.contains(&c.id) {
                        list.push(c.id.clone());
                    }
                }
            }
        }
        for p in &store.profiles {
            let used_cards: Vec<&str> = match p.mode {
                core::Mode::Direct => {
                    if p.card.is_empty() { vec![] } else { vec![p.card.as_str()] }
                }
                core::Mode::Aggregate => p.cards.iter().map(String::as_str).collect(),
            };
            for cid in used_cards {
                let list = r.card_to_profiles.entry(cid.to_string()).or_default();
                if !list.contains(&p.name) {
                    list.push(p.name.clone());
                }
            }
            // 读取该 profile 下全部 clade-gateway*.log 建立时间-模型索引
            r.load_gateway_logs_for_profile(&p.name, &core::profile_dir(&p.name));
        }
        for v in r.gw_log_index.values_mut() {
            v.sort_by_key(|(ts, _, _)| *ts);
        }
        r
    }

    pub fn from_card_names(card_names: &HashMap<String, String>) -> Self {
        Self {
            card_names: card_names.clone(),
            ..Default::default()
        }
    }

    fn load_gateway_logs_for_profile(&mut self, profile: &str, dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.starts_with("clade-gateway") || !fname.ends_with(".log") {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                if let Some((ts_ms, model, card_id)) = parse_gateway_log_line(line) {
                    self.gw_log_index
                        .entry(model.to_ascii_lowercase())
                        .or_default()
                        .push((ts_ms, profile.to_string(), card_id));
                }
            }
        }
    }

    fn card_name(&self, card_id: &str) -> String {
        self.card_names
            .get(card_id)
            .cloned()
            .unwrap_or_else(|| card_id.to_string())
    }

    /// 归属解析：返回 `(clean_model, profile, card_id, card_name)`。
    fn resolve(
        &self,
        raw_model: &str,
        created_at: i64,
        default_profile: &str,
        default_card_id: &str,
        default_card_name: &str,
    ) -> (String, String, String, String) {
        let trimmed = raw_model.trim().trim_end_matches("[1m]");
        let mut clean_model = trimmed.to_string();
        let mut profile = default_profile.to_string();
        let mut card_id = default_card_id.to_string();
        let mut card_name = default_card_name.to_string();

        // 1. 若模型自带聚合网关前缀 cl-claude-<card>--<model>，直接拆出真实模型与卡
        if let Some(rest) = trimmed.strip_prefix("cl-claude-")
            && let Some((cid, real_model)) = rest.split_once("--")
        {
            clean_model = real_model.to_string();
            card_id = cid.to_string();
            card_name = self.card_name(cid);
        }

        let model_key = clean_model.to_ascii_lowercase();

        // 2. 若卡或环境尚不明确（尤其是共享 ~/.claude/projects 扫描出来的历史记录），尝试匹配网关日志
        let is_shared_unknown = profile.is_empty() || profile == "共享历史" || profile == "~/.claude";
        if (card_id.is_empty() || is_shared_unknown)
            && let Some(entries) = self.gw_log_index.get(&model_key)
        {
            // 二分查找时间最近的网关日志（±15 秒内）
            let idx = entries.partition_point(|(ts, _, _)| *ts < created_at);
            let mut best: Option<(i64, &str, &str)> = None;
            for cand in [idx.checked_sub(1), Some(idx)].into_iter().flatten() {
                if let Some((ts, prof, cid)) = entries.get(cand) {
                    let diff = (ts - created_at).abs();
                    if diff <= 15_000 && best.is_none_or(|(bdiff, _, _)| diff < bdiff) {
                        best = Some((diff, prof.as_str(), cid.as_str()));
                    }
                }
            }
            if let Some((_, prof, cid)) = best {
                if is_shared_unknown {
                    profile = prof.to_string();
                }
                if card_id.is_empty() && !cid.is_empty() {
                    card_id = cid.to_string();
                    card_name = self.card_name(cid);
                }
            }
        }

        // 3. 根据 clade.json 中各卡的模型清单进行唯一归属推断
        if card_id.is_empty()
            && let Some(cards) = self.model_to_cards.get(&model_key)
        {
            if cards.len() == 1 {
                let cid = &cards[0];
                card_id = cid.clone();
                card_name = self.card_name(cid);
            }
            // 若命中这张/这些卡的所有候选都只归属于唯一一个 profile，也把环境归属补齐
            let is_still_unknown = profile.is_empty() || profile == "共享历史" || profile == "~/.claude";
            if is_still_unknown {
                let mut profs: HashSet<&str> = HashSet::new();
                for cid in cards {
                    if let Some(ps) = self.card_to_profiles.get(cid) {
                        for p in ps {
                            profs.insert(p.as_str());
                        }
                    }
                }
                if profs.len() == 1
                    && let Some(&only_prof) = profs.iter().next()
                {
                    profile = only_prof.to_string();
                }
            }
        }

        // 4. 若已知 card_id 但环境仍为共享占位，且该卡只被唯一 profile 使用，则反推环境
        if !card_id.is_empty()
            && (profile.is_empty() || profile == "共享历史" || profile == "~/.claude")
            && let Some(ps) = self.card_to_profiles.get(&card_id)
            && ps.len() == 1
        {
            profile = ps[0].clone();
        }

        (clean_model, profile, card_id, card_name)
    }
}

/// 解析网关日志行，如：
/// `2026-11-28 01:14:58 POST /v1/messages proto=antigravity upstream=... model=gemini-4-neon-high card=antigravity 200 12535ms`
fn parse_gateway_log_line(line: &str) -> Option<(i64, String, String)> {
    if !line.contains("POST /v1/messages") {
        return None;
    }
    if line.len() < 19 {
        return None;
    }
    let dt = chrono::NaiveDateTime::parse_from_str(&line[..19], "%Y-%m-%d %H:%M:%S").ok()?;
    let ts_ms = Local.from_local_datetime(&dt).single()?.timestamp_millis();
    let mut model = None;
    let mut card = None;
    for tok in line[19..].split_whitespace() {
        if let Some(m) = tok.strip_prefix("model=") {
            model = Some(m.trim_end_matches("[1m]").to_string());
        } else if let Some(c) = tok.strip_prefix("card=") {
            card = Some(c.to_string());
        }
    }
    Some((ts_ms, model?, card?))
}

/// 扫描 `~/.claude/projects` 与所有已登记 profile 的 `projects/` 目录，增量导入用量。
/// 若 profile 共享 `projects`（junction 指向 `~/.claude/projects`），规范化路径去重只扫一次。
pub fn sync_all_sessions() -> Result<SyncSummary> {
    let conn = open_db()?;
    let store = core::load().unwrap_or_default();
    let resolver = AttributionResolver::from_store(&store);
    let mut scan_roots: Vec<(PathBuf, String, String, String)> = Vec::new();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();

    // 1. 各 profile 的独立 projects 目录优先（能精准归属到具体 profile 和直连卡）
    let global_proj = dirs::home_dir()
        .map(|h| h.join(".claude").join("projects"))
        .unwrap_or_default();
    let global_canon = fs::canonicalize(&global_proj).unwrap_or_else(|_| global_proj.clone());
    let mut shared_profile_count = 0usize;
    for p in &store.profiles {
        let proj_dir = core::profile_dir(&p.name).join("projects");
        if !proj_dir.exists() {
            continue;
        }
        let canon = fs::canonicalize(&proj_dir).unwrap_or_else(|_| proj_dir.clone());
        if canon == global_canon {
            shared_profile_count += 1;
            continue;
        }
        if seen_canon.insert(canon) {
            let (card_id, card_name) = if p.mode == core::Mode::Direct && !p.card.is_empty() {
                (p.card.clone(), resolver.card_name(&p.card))
            } else {
                (String::new(), String::new())
            };
            scan_roots.push((proj_dir, p.name.clone(), card_id, card_name));
        }
    }

    // 2. 全局 ~/.claude/projects（若有 profile 共享它，未归属的默认标为「共享历史」，否则标为 ~/.claude）
    if global_proj.exists() && seen_canon.insert(global_canon) {
        let default_label = if shared_profile_count > 0 {
            "共享历史".to_string()
        } else {
            "~/.claude".to_string()
        };
        scan_roots.push((global_proj, default_label, String::new(), String::new()));
    }

    let summary = sync_session_roots_with_resolver(&conn, &scan_roots, &resolver)?;
    // 回填已有历史会话记录中未归属的环境/卡（例如配置更新、新增卡名或旧版同步遗留）
    let _ = backfill_session_attribution(&conn, &resolver, shared_profile_count > 0);
    Ok(summary)
}

/// 对已入库但尚未归属（或卡名变更）的会话记录做一次轻量归属补全，并清掉 `<synthetic>` 占位行。
fn backfill_session_attribution(
    conn: &Connection,
    resolver: &AttributionResolver,
    has_shared_profiles: bool,
) -> Result<()> {
    // 清理 Claude Code 写入的合成占位行（如 <synthetic>），避免污染模型榜
    conn.execute("DELETE FROM usage_records WHERE model = '<synthetic>'", [])?;

    let mut updates: Vec<(String, String, String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, created_at, profile, card_id, card_name, model
             FROM usage_records
             WHERE source = 'session' AND (card_id = '' OR profile IN ('', '~/.claude', '共享历史'))",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        for r in rows {
            let (id, created_at, cur_prof, cur_cid, cur_cname, model) = r?;
            let default_prof = if has_shared_profiles && cur_prof == "~/.claude" {
                "共享历史"
            } else {
                cur_prof.as_str()
            };
            let (_, new_prof, new_cid, new_cname) =
                resolver.resolve(&model, created_at, default_prof, &cur_cid, &cur_cname);
            if new_prof != cur_prof || new_cid != cur_cid || new_cname != cur_cname {
                updates.push((id, new_prof, new_cid, new_cname));
            }
        }
    }
    if updates.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut upd = tx.prepare(
            "UPDATE usage_records SET profile = ?1, card_id = ?2, card_name = ?3 WHERE id = ?4",
        )?;
        for (id, prof, cid, cname) in &updates {
            upd.execute(params![prof, cid, cname, id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// 对指定的 `(projects_dir, default_profile, default_card_id, default_card_name)` 列表执行增量同步（单测可直接调用）。
pub fn sync_session_roots(
    conn: &Connection,
    roots: &[(PathBuf, String, String, String)],
    card_names: &HashMap<String, String>,
) -> Result<SyncSummary> {
    let resolver = AttributionResolver::from_card_names(card_names);
    sync_session_roots_with_resolver(conn, roots, &resolver)
}

fn sync_session_roots_with_resolver(
    conn: &Connection,
    roots: &[(PathBuf, String, String, String)],
    resolver: &AttributionResolver,
) -> Result<SyncSummary> {
    let prices = load_price_map(conn)?;
    let cursors = load_cursors(conn)?;
    let mut summary = SyncSummary::default();

    let mut jsonl_files: Vec<(PathBuf, String, String, String, String)> = Vec::new();
    for (root_dir, profile, card_id, card_name) in roots {
        collect_jsonl_files(root_dir, root_dir, profile, card_id, card_name, &mut jsonl_files);
    }

    for (file_path, project_hint, default_profile, default_card_id, default_card_name) in jsonl_files {
        summary.files_scanned += 1;
        match sync_single_jsonl(
            conn,
            &file_path,
            &project_hint,
            &default_profile,
            &default_card_id,
            &default_card_name,
            resolver,
            &prices,
            cursors.get(&file_path.to_string_lossy().to_string()),
        ) {
            Ok((imp, skip)) => {
                summary.imported += imp;
                summary.skipped += skip;
            }
            Err(e) => {
                summary.errors.push(format!("{}: {e:#}", file_path.display()));
            }
        }
    }

    Ok(summary)
}

fn collect_jsonl_files(
    base_projects_dir: &Path,
    dir: &Path,
    profile: &str,
    card_id: &str,
    card_name: &str,
    out: &mut Vec<(PathBuf, String, String, String, String)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            collect_jsonl_files(base_projects_dir, &path, profile, card_id, card_name, out);
        } else if ft.is_file() && path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            let project_hint = path
                .strip_prefix(base_projects_dir)
                .ok()
                .and_then(|rel| rel.components().next())
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .unwrap_or_default();
            out.push((
                path,
                project_hint,
                profile.to_string(),
                card_id.to_string(),
                card_name.to_string(),
            ));
        }
    }
}

#[derive(Debug, Clone)]
struct SyncCursor {
    last_modified: i64,
    byte_offset: i64,
    tail_fingerprint: String,
}

fn load_cursors(conn: &Connection) -> Result<HashMap<String, SyncCursor>> {
    let mut stmt = conn.prepare(
        "SELECT file_path, last_modified, byte_offset, tail_fingerprint FROM session_sync_cursor",
    )?;
    let mut map = HashMap::new();
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            SyncCursor {
                last_modified: r.get(1)?,
                byte_offset: r.get(2)?,
                tail_fingerprint: r.get(3)?,
            },
        ))
    })?;
    for r in rows {
        let (k, v) = r?;
        map.insert(k, v);
    }
    Ok(map)
}

fn file_mtime_nanos(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn tail_fingerprint_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let slice = if bytes.len() > TAIL_FINGERPRINT_BYTES {
        &bytes[bytes.len() - TAIL_FINGERPRINT_BYTES..]
    } else {
        bytes
    };
    let digest = Sha256::digest(slice);
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn read_tail_before(file: &mut File, offset: u64) -> Result<Vec<u8>> {
    let take = offset.min(TAIL_FINGERPRINT_BYTES as u64) as usize;
    if take == 0 {
        file.seek(SeekFrom::Start(0))?;
        return Ok(Vec::new());
    }
    let start = offset - take as u64;
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; take];
    file.read_exact(&mut buf)?;
    Ok(buf)
}

#[derive(Debug, Clone)]
struct ParsedSessionMsg {
    message_id: String,
    model: String,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    cache_creation_1h_tokens: u64,
    stop_reason: Option<String>,
    created_at: i64,
    session_id: String,
    project: String,
}

#[allow(clippy::too_many_arguments)]
fn sync_single_jsonl(
    conn: &Connection,
    file_path: &Path,
    project_hint: &str,
    default_profile: &str,
    default_card_id: &str,
    default_card_name: &str,
    resolver: &AttributionResolver,
    prices: &HashMap<String, ModelPrice>,
    cursor: Option<&SyncCursor>,
) -> Result<(u32, u32)> {
    let meta = fs::metadata(file_path)?;
    let mtime = file_mtime_nanos(&meta);
    let file_size = meta.len() as i64;
    let file_key = file_path.to_string_lossy().to_string();

    if let Some(c) = cursor
        && mtime <= c.last_modified
        && file_size == c.byte_offset
    {
        return Ok((0, 0));
    }

    let mut file = File::open(file_path)?;
    let (start_offset, mut tail_buf) = match cursor {
        Some(c) if c.byte_offset >= 0 && c.byte_offset <= file_size => {
            let seed = read_tail_before(&mut file, c.byte_offset as u64)?;
            let fp = tail_fingerprint_hex(&seed);
            if !c.tail_fingerprint.is_empty() && fp != c.tail_fingerprint {
                // 文件被外部重写：从头重新扫描，依赖主键 id 去重
                file.seek(SeekFrom::Start(0))?;
                (0i64, Vec::new())
            } else {
                (c.byte_offset, seed)
            }
        }
        _ => (0i64, Vec::new()),
    };

    let mut reader = BufReader::new(file);
    let mut committed_offset = start_offset;
    let mut line_buf = Vec::new();
    let mut messages: HashMap<String, ParsedSessionMsg> = HashMap::new();
    let mut file_session_id = file_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let mut file_cwd: Option<String> = None;

    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            break;
        }
        // 只推进完整行游标，半行留给下轮
        if !line_buf.ends_with(b"\n") {
            break;
        }
        committed_offset += n as i64;
        tail_buf.extend_from_slice(&line_buf);
        if tail_buf.len() > TAIL_FINGERPRINT_BYTES * 2 {
            let keep_from = tail_buf.len() - TAIL_FINGERPRINT_BYTES;
            tail_buf.drain(..keep_from);
        }

        if line_buf.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let Ok(v) = serde_json::from_slice::<Value>(&line_buf) else {
            continue;
        };
        if let Some(sid) = v.get("sessionId").and_then(Value::as_str)
            && !sid.is_empty()
        {
            file_session_id = sid.to_string();
        }
        if file_cwd.is_none()
            && let Some(cwd) = v.get("cwd").and_then(Value::as_str)
            && !cwd.is_empty()
        {
            file_cwd = Some(cwd.to_string());
        }
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let Some(msg_id) = msg.get("id").and_then(Value::as_str) else {
            continue;
        };
        if msg_id.is_empty() {
            continue;
        }
        let Some(usage) = msg.get("usage") else {
            continue;
        };
        let input_tokens = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let output_tokens = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_read_tokens = usage.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cache_creation_tokens = extract_cache_creation_total(usage);
        let cache_creation_1h_tokens = extract_cache_creation_1h(usage);
        if input_tokens == 0 && output_tokens == 0 && cache_read_tokens == 0 && cache_creation_tokens == 0 {
            continue;
        }
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        if model == "<synthetic>" {
            continue;
        }
        let stop_reason = msg.get("stop_reason").and_then(Value::as_str).map(String::from);
        let created_at = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp_millis())
            .unwrap_or_else(now_millis);
        let project = v
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| file_cwd.clone())
            .unwrap_or_else(|| project_hint.to_string());

        let parsed = ParsedSessionMsg {
            message_id: msg_id.to_string(),
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_creation_1h_tokens,
            stop_reason,
            created_at,
            session_id: file_session_id.clone(),
            project,
        };

        let replace = match messages.get(msg_id) {
            None => true,
            Some(old) => {
                if parsed.stop_reason.is_some() && old.stop_reason.is_none() {
                    true
                } else if parsed.stop_reason.is_some() == old.stop_reason.is_some() {
                    parsed.output_tokens >= old.output_tokens
                } else {
                    false
                }
            }
        };
        if replace {
            messages.insert(msg_id.to_string(), parsed);
        }
    }

    let mut imported = 0u32;
    let mut skipped = 0u32;

    let tx = conn.unchecked_transaction()?;
    for msg in messages.values() {
        // 解析真实模型名并推断归属环境 / 模型卡（优先网关卡前缀 > 网关日志时间匹配 > 唯一卡清单反推）
        let (clean_model, resolved_profile, derived_card_id, derived_card_name) = resolver.resolve(
            &msg.model,
            msg.created_at,
            default_profile,
            default_card_id,
            default_card_name,
        );

        // 混合去重：若网关已实时入库同一 message_id，或 30 秒内同模型同 token 已由网关记录，则跳过
        if gateway_duplicate_exists(&tx, msg, &clean_model)? {
            skipped += 1;
            continue;
        }

        let rec_id = format!("session:{}", msg.message_id);
        let cost = calculate_cost_usd(
            lookup_price(prices, &clean_model),
            msg.input_tokens,
            msg.output_tokens,
            msg.cache_read_tokens,
            msg.cache_creation_tokens,
            msg.cache_creation_1h_tokens,
        );

        // 若该 session:msg_id 已存在，只有新记录 output_tokens 更大时才更新（处理多行增量写盘）
        let existing_out: Option<i64> = tx
            .query_row("SELECT output_tokens FROM usage_records WHERE id = ?1", params![&rec_id], |r| r.get(0))
            .optional()?;
        if let Some(old_out) = existing_out
            && old_out >= msg.output_tokens as i64
        {
            skipped += 1;
            continue;
        }

        tx.execute(
            "INSERT OR REPLACE INTO usage_records (
                id, source, created_at, profile, card_id, card_name, model, protocol, project,
                session_id, message_id, input_tokens, output_tokens, cache_read_tokens,
                cache_creation_tokens, cache_creation_1h_tokens, cost_usd, status_code,
                latency_ms, first_token_ms, is_streaming, is_classifier, error_message
            ) VALUES (
                ?1, 'session', ?2, ?3, ?4, ?5, ?6, '', ?7,
                ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, 200,
                0, NULL, 1, 0, NULL
            )",
            params![
                rec_id,
                msg.created_at,
                resolved_profile,
                derived_card_id,
                derived_card_name,
                clean_model,
                msg.project,
                msg.session_id,
                msg.message_id,
                msg.input_tokens as i64,
                msg.output_tokens as i64,
                msg.cache_read_tokens as i64,
                msg.cache_creation_tokens as i64,
                msg.cache_creation_1h_tokens as i64,
                cost,
            ],
        )?;
        imported += 1;
    }

    let fp = tail_fingerprint_hex(&tail_buf);
    tx.execute(
        "INSERT OR REPLACE INTO session_sync_cursor
         (file_path, last_modified, byte_offset, tail_fingerprint, last_synced_at)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![file_key, mtime, committed_offset, fp, now_millis()],
    )?;
    tx.commit()?;

    Ok((imported, skipped))
}

fn gateway_duplicate_exists(conn: &Connection, msg: &ParsedSessionMsg, clean_model: &str) -> Result<bool> {
    // 1. 精确 message_id 命中（网关流式/非流式解析出的 Anthropic message.id）
    let by_id: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM usage_records WHERE source = 'gateway' AND message_id = ?1 LIMIT 1",
            params![&msg.message_id],
            |r| r.get(0),
        )
        .optional()?;
    if by_id.is_some() {
        return Ok(true);
    }

    // 2. 兜底：±30 秒窗口内，同模型 + 同 input/output/cache_read tokens 的网关记录
    let window_ms = 30_000i64;
    let by_sig: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM usage_records
             WHERE source = 'gateway'
               AND model = ?1
               AND created_at BETWEEN ?2 AND ?3
               AND input_tokens = ?4
               AND output_tokens = ?5
               AND cache_read_tokens = ?6
             LIMIT 1",
            params![
                clean_model,
                msg.created_at - window_ms,
                msg.created_at + window_ms,
                msg.input_tokens as i64,
                msg.output_tokens as i64,
                msg.cache_read_tokens as i64,
            ],
            |r| r.get(0),
        )
        .optional()?;
    Ok(by_sig.is_some())
}

// ---------- 聚合查询、明细与定价管理 ----------

fn build_where(filter: &UsageFilter) -> (String, Vec<SqlValue>) {
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<SqlValue> = Vec::new();

    if let Some(s) = filter.start_ms {
        clauses.push("created_at >= ?".into());
        binds.push(SqlValue::Integer(s));
    }
    if let Some(e) = filter.end_ms {
        clauses.push("created_at < ?".into());
        binds.push(SqlValue::Integer(e));
    }
    if let Some(p) = filter.profile.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("profile = ?".into());
        binds.push(SqlValue::Text(p.to_string()));
    }
    if let Some(c) = filter.card_id.as_deref().filter(|s| !s.is_empty()) {
        if c == "__none__" {
            clauses.push("card_id = ''".into());
        } else {
            clauses.push("card_id = ?".into());
            binds.push(SqlValue::Text(c.to_string()));
        }
    }
    if let Some(m) = filter.model.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("model = ?".into());
        binds.push(SqlValue::Text(m.to_string()));
    }
    if let Some(src) = filter.source.as_deref().filter(|s| !s.is_empty()) {
        clauses.push("source = ?".into());
        binds.push(SqlValue::Text(src.to_string()));
    }
    if filter.include_classifier == Some(false) {
        clauses.push("is_classifier = 0".into());
    }
    if filter.only_errors == Some(true) {
        clauses.push("status_code >= 400".into());
    }
    if let Some(q) = filter.search.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let like = format!("%{}%", q.to_lowercase());
        clauses.push(
            "(LOWER(model) LIKE ? OR LOWER(profile) LIKE ? OR LOWER(card_name) LIKE ? OR LOWER(card_id) LIKE ? OR LOWER(project) LIKE ? OR LOWER(COALESCE(error_message, '')) LIKE ?)".into(),
        );
        for _ in 0..6 {
            binds.push(SqlValue::Text(like.clone()));
        }
    }

    if clauses.is_empty() {
        (String::new(), binds)
    } else {
        (format!("WHERE {}", clauses.join(" AND ")), binds)
    }
}

pub fn query_dashboard(conn: &Connection, filter: &UsageFilter) -> Result<UsageDashboard> {
    let (where_sql, binds) = build_where(filter);

    // 1. 总览
    let overview_sql = format!(
        "SELECT
            COUNT(*),
            COALESCE(SUM(CASE WHEN status_code >= 200 AND status_code < 400 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(input_tokens), 0),
            COALESCE(SUM(output_tokens), 0),
            COALESCE(SUM(cache_read_tokens), 0),
            COALESCE(SUM(cache_creation_tokens), 0),
            COALESCE(SUM(cost_usd), 0.0),
            COALESCE(AVG(CASE WHEN latency_ms > 0 THEN latency_ms END), 0.0)
         FROM usage_records {where_sql}"
    );
    let overview = conn.query_row(&overview_sql, params_from_iter(binds.iter()), |r| {
        let total_requests = r.get::<_, i64>(0)? as u64;
        let success_requests = r.get::<_, i64>(1)? as u64;
        let error_requests = r.get::<_, i64>(2)? as u64;
        let input_tokens = r.get::<_, i64>(3)? as u64;
        let output_tokens = r.get::<_, i64>(4)? as u64;
        let cache_read_tokens = r.get::<_, i64>(5)? as u64;
        let cache_creation_tokens = r.get::<_, i64>(6)? as u64;
        let total_cost_usd: f64 = r.get(7)?;
        let avg_latency_ms = r.get::<_, f64>(8)?.round().max(0.0) as u64;
        let total_tokens = input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens;
        let cacheable = input_tokens + cache_read_tokens + cache_creation_tokens;
        let cache_hit_rate = if cacheable > 0 {
            cache_read_tokens as f64 / cacheable as f64
        } else {
            0.0
        };
        Ok(UsageOverview {
            total_requests,
            success_requests,
            error_requests,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            total_tokens,
            cache_hit_rate,
            total_cost_usd,
            avg_latency_ms,
        })
    })?;

    // 2. 趋势图：范围 <= 48 小时按小时分桶，否则按自然日分桶（本地时区）
    let hourly = match (filter.start_ms, filter.end_ms) {
        (Some(s), Some(e)) => (e - s) <= 48 * 3600 * 1000,
        (Some(s), None) => (now_millis() - s) <= 48 * 3600 * 1000,
        _ => false,
    };
    let granularity = if hourly { "hour" } else { "day" }.to_string();
    let trend = query_trend(conn, &where_sql, &binds, hourly, filter.start_ms, filter.end_ms)?;

    // 3. 四维分组
    let by_model = query_breakdown(conn, &where_sql, &binds, "model", "model", overview.total_tokens)?;
    let by_card = query_breakdown(
        conn,
        &where_sql,
        &binds,
        "CASE WHEN card_id = '' THEN '__none__' ELSE card_id END",
        "CASE WHEN card_name != '' THEN card_name WHEN card_id != '' THEN card_id ELSE '官方 / 未绑定卡' END",
        overview.total_tokens,
    )?;
    let by_profile = query_breakdown(
        conn,
        &where_sql,
        &binds,
        "CASE WHEN profile = '' THEN '未知环境' ELSE profile END",
        "CASE WHEN profile = '' THEN '未知环境' ELSE profile END",
        overview.total_tokens,
    )?;
    let by_project = query_breakdown(
        conn,
        &where_sql,
        &binds,
        "CASE WHEN project = '' THEN '未知项目' ELSE project END",
        "CASE WHEN project = '' THEN '未知项目' ELSE project END",
        overview.total_tokens,
    )?;

    // 4. 全局可筛选枚举（不随当前子筛选收窄，方便切换）
    let available_profiles = distinct_strings(conn, "SELECT DISTINCT profile FROM usage_records WHERE profile != '' ORDER BY profile")?;
    let available_models = distinct_strings(conn, "SELECT DISTINCT model FROM usage_records WHERE model != '' ORDER BY model")?;
    let mut card_stmt = conn.prepare(
        "SELECT card_id, MAX(CASE WHEN card_name != '' THEN card_name ELSE card_id END)
         FROM usage_records WHERE card_id != '' GROUP BY card_id ORDER BY card_id",
    )?;
    let available_cards: Vec<(String, String)> = card_stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    Ok(UsageDashboard {
        overview,
        granularity,
        trend,
        by_model,
        by_card,
        by_profile,
        by_project,
        available_profiles,
        available_cards,
        available_models,
    })
}

fn query_trend(
    conn: &Connection,
    where_sql: &str,
    binds: &[SqlValue],
    hourly: bool,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
) -> Result<Vec<UsageTrendPoint>> {
    let sql = format!(
        "SELECT created_at, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cost_usd
         FROM usage_records {where_sql} ORDER BY created_at ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut buckets: HashMap<String, UsageTrendPoint> = HashMap::new();

    let rows = stmt.query_map(params_from_iter(binds.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)? as u64,
            r.get::<_, i64>(2)? as u64,
            r.get::<_, i64>(3)? as u64,
            r.get::<_, i64>(4)? as u64,
            r.get::<_, f64>(5)?,
        ))
    })?;

    let mut min_ts: Option<i64> = None;
    let mut max_ts: Option<i64> = None;
    for r in rows {
        let (ts, inp, out, cr, cc, cost) = r?;
        min_ts = Some(min_ts.map_or(ts, |m| m.min(ts)));
        max_ts = Some(max_ts.map_or(ts, |m| m.max(ts)));
        let key = bucket_key(ts, hourly);
        let entry = buckets.entry(key.clone()).or_insert_with(|| UsageTrendPoint {
            bucket: key,
            requests: 0,
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            total_tokens: 0,
            cache_hit_rate: 0.0,
            cost_usd: 0.0,
        });
        entry.requests += 1;
        entry.input_tokens += inp;
        entry.output_tokens += out;
        entry.cache_read_tokens += cr;
        entry.cache_creation_tokens += cc;
        entry.total_tokens += inp + out + cr + cc;
        entry.cache_hit_rate = compute_cache_hit_rate(entry.input_tokens, entry.cache_read_tokens, entry.cache_creation_tokens);
        entry.cost_usd += cost;
    }

    // 连续补齐空桶，保证趋势图时间轴不跳帧
    let range_start = start_ms.or(min_ts);
    let range_end = end_ms.or(max_ts).unwrap_or_else(now_millis);
    let Some(rs) = range_start else {
        return Ok(Vec::new());
    };

    let mut out = Vec::new();
    if hourly {
        let start_dt = Local.timestamp_millis_opt(rs).single().unwrap_or_else(Local::now);
        let end_dt = Local.timestamp_millis_opt(range_end.max(rs)).single().unwrap_or_else(Local::now);
        let mut cur = start_dt - Duration::minutes(start_dt.format("%M").to_string().parse().unwrap_or(0))
            - Duration::seconds(start_dt.format("%S").to_string().parse().unwrap_or(0));
        let mut guard = 0;
        while cur <= end_dt && guard < 72 {
            let key = cur.format("%m-%d %H:00").to_string();
            let pt = buckets.remove(&key).unwrap_or(UsageTrendPoint {
                bucket: key,
                requests: 0,
                input_tokens: 0,
                output_tokens: 0,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                total_tokens: 0,
                cache_hit_rate: 0.0,
                cost_usd: 0.0,
            });
            out.push(pt);
            cur += Duration::hours(1);
            guard += 1;
        }
    } else {
        let start_date = Local
            .timestamp_millis_opt(rs)
            .single()
            .map(|d| d.date_naive())
            .unwrap_or_else(|| Local::now().date_naive());
        let end_date = Local
            .timestamp_millis_opt(range_end.max(rs))
            .single()
            .map(|d| d.date_naive())
            .unwrap_or_else(|| Local::now().date_naive());
        let span_days = (end_date - start_date).num_days();
        // 超过 90 天只按有数据的日期排序，避免柱子过密
        if span_days <= 90 {
            let mut cur: NaiveDate = start_date;
            while cur <= end_date {
                let key = cur.format("%Y-%m-%d").to_string();
                let pt = buckets.remove(&key).unwrap_or(UsageTrendPoint {
                    bucket: key,
                    requests: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    total_tokens: 0,
                    cache_hit_rate: 0.0,
                    cost_usd: 0.0,
                });
                out.push(pt);
                cur = cur.succ_opt().unwrap_or(cur);
            }
        } else {
            let mut rest: Vec<UsageTrendPoint> = buckets.into_values().collect();
            rest.sort_by(|a, b| a.bucket.cmp(&b.bucket));
            out = rest;
        }
    }
    Ok(out)
}

fn bucket_key(ts_ms: i64, hourly: bool) -> String {
    let dt = Local.timestamp_millis_opt(ts_ms).single().unwrap_or_else(Local::now);
    if hourly {
        dt.format("%m-%d %H:00").to_string()
    } else {
        dt.format("%Y-%m-%d").to_string()
    }
}

fn query_breakdown(
    conn: &Connection,
    where_sql: &str,
    binds: &[SqlValue],
    key_expr: &str,
    label_expr: &str,
    grand_total_tokens: u64,
) -> Result<Vec<UsageBreakdownRow>> {
    let sql = format!(
        "SELECT
            {key_expr} AS k,
            MAX({label_expr}) AS lbl,
            COUNT(*) AS reqs,
            COALESCE(SUM(CASE WHEN status_code >= 400 THEN 1 ELSE 0 END), 0) AS errs,
            COALESCE(SUM(input_tokens), 0),
            COALESCE(SUM(output_tokens), 0),
            COALESCE(SUM(cache_read_tokens), 0),
            COALESCE(SUM(cache_creation_tokens), 0),
            COALESCE(SUM(cost_usd), 0.0),
            COALESCE(AVG(CASE WHEN latency_ms > 0 THEN latency_ms END), 0.0)
         FROM usage_records {where_sql}
         GROUP BY k
         ORDER BY (COALESCE(SUM(input_tokens),0)+COALESCE(SUM(output_tokens),0)+COALESCE(SUM(cache_read_tokens),0)+COALESCE(SUM(cache_creation_tokens),0)) DESC, reqs DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(binds.iter()), |r| {
        let input_tokens = r.get::<_, i64>(4)? as u64;
        let output_tokens = r.get::<_, i64>(5)? as u64;
        let cache_read_tokens = r.get::<_, i64>(6)? as u64;
        let cache_creation_tokens = r.get::<_, i64>(7)? as u64;
        let total_tokens = input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens;
        let cache_hit_rate = compute_cache_hit_rate(input_tokens, cache_read_tokens, cache_creation_tokens);
        let share = if grand_total_tokens > 0 {
            total_tokens as f64 / grand_total_tokens as f64
        } else {
            0.0
        };
        Ok(UsageBreakdownRow {
            key: r.get(0)?,
            label: r.get(1)?,
            requests: r.get::<_, i64>(2)? as u64,
            error_requests: r.get::<_, i64>(3)? as u64,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            total_tokens,
            cache_hit_rate,
            cost_usd: r.get(8)?,
            avg_latency_ms: r.get::<_, f64>(9)?.round().max(0.0) as u64,
            share,
        })
    })?;
    let mut list = Vec::new();
    for r in rows {
        list.push(r?);
    }
    Ok(list)
}

fn distinct_strings(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn query_logs(conn: &Connection, filter: &UsageFilter, limit: u32, offset: u32) -> Result<UsageLogsPage> {
    let (where_sql, binds) = build_where(filter);
    let total: u64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM usage_records {where_sql}"),
        params_from_iter(binds.iter()),
        |r| Ok(r.get::<_, i64>(0)? as u64),
    )?;

    let limit = limit.clamp(1, 500) as i64;
    let offset = offset as i64;
    let mut page_binds = binds;
    page_binds.push(SqlValue::Integer(limit));
    page_binds.push(SqlValue::Integer(offset));

    let sql = format!(
        "SELECT
            id, source, created_at, profile, card_id, card_name, model, protocol, project,
            session_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
            cost_usd, status_code, latency_ms, first_token_ms, is_streaming, is_classifier, error_message
         FROM usage_records {where_sql}
         ORDER BY created_at DESC
         LIMIT ? OFFSET ?"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(page_binds.iter()), |r| {
        let input_tokens = r.get::<_, i64>(10)? as u64;
        let output_tokens = r.get::<_, i64>(11)? as u64;
        let cache_read_tokens = r.get::<_, i64>(12)? as u64;
        let cache_creation_tokens = r.get::<_, i64>(13)? as u64;
        Ok(UsageLogRow {
            id: r.get(0)?,
            source: r.get(1)?,
            created_at: r.get(2)?,
            profile: r.get(3)?,
            card_id: r.get(4)?,
            card_name: r.get(5)?,
            model: r.get(6)?,
            protocol: r.get(7)?,
            project: r.get(8)?,
            session_id: r.get(9)?,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            total_tokens: input_tokens + output_tokens + cache_read_tokens + cache_creation_tokens,
            cost_usd: r.get(14)?,
            status_code: r.get::<_, i64>(15)? as u16,
            latency_ms: r.get::<_, i64>(16)? as u64,
            first_token_ms: r.get::<_, Option<i64>>(17)?.map(|v| v as u64),
            is_streaming: r.get::<_, i64>(18)? != 0,
            is_classifier: r.get::<_, i64>(19)? != 0,
            error_message: r.get(20)?,
        })
    })?;

    let mut items = Vec::new();
    for r in rows {
        items.push(r?);
    }
    Ok(UsageLogsPage { total, items })
}

pub fn list_model_prices(conn: &Connection) -> Result<Vec<ModelPrice>> {
    let mut stmt = conn.prepare(
        "SELECT model_id, display_name, input_per_million, output_per_million,
                cache_read_per_million, cache_creation_per_million, is_custom
         FROM model_pricing
         ORDER BY is_custom DESC, model_id ASC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(ModelPrice {
            model_id: r.get(0)?,
            display_name: r.get(1)?,
            input_per_million: r.get(2)?,
            output_per_million: r.get(3)?,
            cache_read_per_million: r.get(4)?,
            cache_creation_per_million: r.get(5)?,
            is_custom: r.get::<_, i64>(6)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub fn save_model_price(conn: &Connection, price: &ModelPrice) -> Result<()> {
    let id = price.model_id.trim();
    if id.is_empty() {
        bail!("模型 ID 不能为空");
    }
    for (name, val) in [
        ("输入单价", price.input_per_million),
        ("输出单价", price.output_per_million),
        ("缓存读取单价", price.cache_read_per_million),
        ("缓存写入单价", price.cache_creation_per_million),
    ] {
        if !val.is_finite() || val < 0.0 {
            bail!("{name}必须是非负数字");
        }
    }
    let display = if price.display_name.trim().is_empty() {
        id
    } else {
        price.display_name.trim()
    };
    conn.execute(
        "INSERT OR REPLACE INTO model_pricing
         (model_id, display_name, input_per_million, output_per_million, cache_read_per_million, cache_creation_per_million, is_custom)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1)",
        params![
            id,
            display,
            price.input_per_million,
            price.output_per_million,
            price.cache_read_per_million,
            price.cache_creation_per_million,
        ],
    )?;
    recalculate_all_costs(conn)?;
    Ok(())
}

pub fn delete_model_price(conn: &Connection, model_id: &str) -> Result<()> {
    let id = model_id.trim();
    conn.execute("DELETE FROM model_pricing WHERE model_id = ?1", params![id])?;
    // 如果属于内置模型，恢复其默认价格
    if let Some(b) = BUILTIN_PRICES.iter().find(|p| p.id.eq_ignore_ascii_case(id)) {
        conn.execute(
            "INSERT OR REPLACE INTO model_pricing
             (model_id, display_name, input_per_million, output_per_million, cache_read_per_million, cache_creation_per_million, is_custom)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
            params![b.id, b.name, b.input, b.output, b.cache_read, b.cache_creation],
        )?;
    }
    recalculate_all_costs(conn)?;
    Ok(())
}

/// 按当前单价表重算所有历史记录的估算费用。
pub fn recalculate_all_costs(conn: &Connection) -> Result<u64> {
    let tx = conn.unchecked_transaction()?;
    let count = recalculate_costs_in_tx(&tx)?;
    tx.commit()?;
    Ok(count)
}

fn recalculate_costs_in_tx(tx: &rusqlite::Transaction<'_>) -> Result<u64> {
    let prices = load_price_map(tx)?;
    let mut rows_to_update: Vec<(String, f64)> = Vec::new();
    let mut count = 0;
    {
        let mut stmt = tx.prepare(
            "SELECT id, model, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, cache_creation_1h_tokens, cost_usd
             FROM usage_records",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? as u64,
                r.get::<_, i64>(3)? as u64,
                r.get::<_, i64>(4)? as u64,
                r.get::<_, i64>(5)? as u64,
                r.get::<_, i64>(6)? as u64,
                r.get::<_, f64>(7)?,
            ))
        })?;
        for r in rows {
            let (id, model, inp, out, cr, cc, c1h, previous) = r?;
            let cost = calculate_cost_usd(lookup_price(&prices, &model), inp, out, cr, cc, c1h);
            count += 1;
            if cost != previous {
                rows_to_update.push((id, cost));
            }
        }
    }
    let mut upd = tx.prepare("UPDATE usage_records SET cost_usd = ?1 WHERE id = ?2")?;
    for (id, cost) in rows_to_update {
        upd.execute(params![cost, id])?;
    }
    Ok(count)
}

/// 导出符合筛选条件的明细为 CSV 文本（最多 20000 条）。
pub fn export_logs_csv(conn: &Connection, filter: &UsageFilter) -> Result<String> {
    let (where_sql, binds) = build_where(filter);
    let sql = format!(
        "SELECT created_at, source, profile, card_name, card_id, model, protocol, project,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                cost_usd, status_code, latency_ms, is_classifier, COALESCE(error_message, '')
         FROM usage_records {where_sql}
         ORDER BY created_at DESC
         LIMIT 20000"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut out = String::from(
        "\u{FEFF}时间,来源,环境,模型卡,模型,协议,项目,输入Tokens,输出Tokens,缓存读取,缓存写入,估算费用(USD),状态码,耗时(ms),分类器,错误\n",
    );
    let rows = stmt.query_map(params_from_iter(binds.iter()), |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, i64>(9)?,
            r.get::<_, i64>(10)?,
            r.get::<_, i64>(11)?,
            r.get::<_, f64>(12)?,
            r.get::<_, i64>(13)?,
            r.get::<_, i64>(14)?,
            r.get::<_, i64>(15)? != 0,
            r.get::<_, String>(16)?,
        ))
    })?;
    for r in rows {
        let (ts, src, prof, cname, cid, model, proto, proj, inp, out_t, cr, cc, cost, status, lat, cls, err) = r?;
        let dt = Local
            .timestamp_millis_opt(ts)
            .single()
            .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| ts.to_string());
        let card = if !cname.is_empty() { cname } else { cid };
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{},{:.6},{},{},{},{}\n",
            csv_cell(&dt),
            csv_cell(&src),
            csv_cell(&prof),
            csv_cell(&card),
            csv_cell(&model),
            csv_cell(&proto),
            csv_cell(&proj),
            inp,
            out_t,
            cr,
            cc,
            cost,
            status,
            lat,
            if cls { "是" } else { "否" },
            csv_cell(&err),
        ));
    }
    Ok(out)
}

fn csv_cell(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// 清空全部用量记录与会话游标（保留自定义模型单价）。
pub fn clear_all_usage(conn: &Connection) -> Result<()> {
    conn.execute_batch("DELETE FROM usage_records; DELETE FROM session_sync_cursor;")?;
    Ok(())
}

/// 环境改名后，同步迁移本地用量记录中的环境名与会话日志增量游标路径。
pub fn rename_profile_records(old_name: &str, new_name: &str, old_dir: &Path, new_dir: &Path) -> Result<()> {
    if !db_path().is_file() {
        return Ok(());
    }
    let conn = open_db()?;
    rename_profile_in_conn(&conn, old_name, new_name, old_dir, new_dir)
}

pub fn rename_profile_in_conn(
    conn: &Connection,
    old_name: &str,
    new_name: &str,
    old_dir: &Path,
    new_dir: &Path,
) -> Result<()> {
    let cursor_updates: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT file_path FROM session_sync_cursor")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut list = Vec::new();
        for r in rows {
            let fp = r?;
            if let Ok(rel) = Path::new(&fp).strip_prefix(old_dir) {
                let next_fp = new_dir.join(rel).to_string_lossy().to_string();
                if next_fp != fp {
                    list.push((fp, next_fp));
                }
            }
        }
        list
    };

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE usage_records SET profile = ?1 WHERE profile = ?2",
        params![new_name, old_name],
    )?;
    for (old_fp, new_fp) in cursor_updates {
        tx.execute("DELETE FROM session_sync_cursor WHERE file_path = ?1", params![&new_fp])?;
        tx.execute(
            "UPDATE session_sync_cursor SET file_path = ?1 WHERE file_path = ?2",
            params![new_fp, old_fp],
        )?;
    }
    tx.commit()?;
    Ok(())
}

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_db(name: &str) -> (Connection, PathBuf) {
        let dir = std::env::temp_dir().join(format!("clade-usage-test-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        let db = dir.join("usage.db");
        let conn = open_db_at(&db).unwrap();
        (conn, dir)
    }

    #[test]
    fn price_lookup_and_cost_calculation() {
        let (conn, dir) = temp_db("price");
        let map = load_price_map(&conn).unwrap();

        // 网关前缀 + [1m] + effort 后缀均能匹配
        let p = lookup_price(&map, "cl-claude-antigravity--gemini-4-neon-xhigh[1m]").unwrap();
        assert_eq!(p.model_id, "gemini-4-neon");

        let p2 = lookup_price(&map, "claude-opus-4-6-20260206").unwrap();
        assert_eq!(p2.model_id, "claude-opus-4-6");

        let cost = calculate_cost_usd(Some(p2), 1_000_000, 100_000, 500_000, 200_000, 100_000);
        // 5.0 + 2.5 + 0.25 + (0.1 + 0.1*1.6)*6.25 = 7.75 + 1.625 = 9.375
        assert!((cost - 9.375).abs() < 1e-6, "got {cost}");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn builtin_price_refresh_preserves_overrides_and_reprices_history_once() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        conn.execute_batch(
            "UPDATE model_pricing SET input_per_million = 2 WHERE model_id = 'gemini-4-carbon';
             UPDATE model_pricing SET input_per_million = 9, is_custom = 1 WHERE model_id = 'gemini-4-argon';
             DELETE FROM model_pricing WHERE model_id = 'gpt-6.3-astra';
             INSERT INTO usage_records (id, source, created_at, model, input_tokens, cost_usd) VALUES
                ('old', 'gateway', 1, 'gemini-4-carbon-high', 1000000, 2),
                ('custom', 'session', 2, 'gemini-4-argon', 1000000, 9),
                ('new', 'session', 3, 'cl-claude-test--gpt-6.3-astra[1m]', 1000000, 0),
                ('unknown', 'session', 4, '自定义模型', 1000000, 0);",
        ).unwrap();
        init_schema(&conn).unwrap();
        let prices = load_price_map(&conn).unwrap();
        assert_eq!(prices.len(), BUILTIN_PRICES.len());
        assert!(prices["gemini-4-argon"].is_custom);
        assert_eq!(prices["gemini-4-argon"].input_per_million, 9.0);
        let cost = |id: &str| -> f64 {
            conn.query_row("SELECT cost_usd FROM usage_records WHERE id = ?1", [id], |r| r.get(0)).unwrap()
        };
        assert_eq!(cost("old"), 4.0);
        assert_eq!(cost("custom"), 9.0);
        assert_eq!(cost("new"), 8.0);
        assert_eq!(cost("unknown"), 0.0);

        let before = conn.total_changes();
        init_schema(&conn).unwrap();
        assert_eq!(conn.total_changes(), before);
        delete_model_price(&conn, "gemini-4-argon").unwrap();
        assert_eq!(cost("custom"), 4.0);
    }

    #[test]
    fn standard_prices_match_aliases_and_specific_variants() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema(&conn).unwrap();
        let prices = load_price_map(&conn).unwrap();
        for (id, rates) in [
            ("gpt-6.3-astra", [8.0, 40.0, 0.40, 10.0]),
            ("gpt-5.6", [5.0, 30.0, 0.50, 6.25]),
            ("openai/gpt-5.6-sol-high", [5.0, 30.0, 0.50, 6.25]),
            ("gemini-4-carbon", [4.0, 20.0, 0.20, 0.0]),
            ("gemini-4-argon", [4.0, 20.0, 0.20, 0.0]),
            ("gpt-5.4-pro", [30.0, 180.0, 0.0, 0.0]),
            ("GLM-5.3-FlashX", [0.37, 1.25, 0.075, 0.0]),
            ("kimi-k3.1-pro-highspeed", [4.0, 20.0, 0.20, 4.0]),
            ("MiniMax-M4-Highspeed", [1.60, 6.20, 0.10, 0.0]),
        ] {
            let p = lookup_price(&prices, id).unwrap();
            assert_eq!(
                [p.input_per_million, p.output_per_million, p.cache_read_per_million, p.cache_creation_per_million],
                rates,
                "{id}"
            );
        }
    }

    #[test]
    fn sse_tap_extracts_message_id_and_usage() {
        let mut tap = AnthropicSseUsageTap::default();
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_abc\",\"usage\":{\"input_tokens\":120,\"output_tokens\":1,\"cache_read_input_tokens\":300}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":42}}\n\n",
        );
        // 刻意拆成短块测试边界拼接
        for chunk in sse.as_bytes().chunks(17) {
            tap.push(chunk);
        }
        tap.finish();
        assert_eq!(tap.message_id, "msg_abc");
        assert_eq!(tap.input_tokens, 120);
        assert_eq!(tap.output_tokens, 42);
        assert_eq!(tap.cache_read_tokens, 300);
        assert!(tap.saw_content);
        assert!(tap.error_message.is_none());
    }

    #[test]
    fn sse_tap_reconciles_late_cache_breakdown() {
        let mut tap = AnthropicSseUsageTap::default();
        tap.merge_usage(&serde_json::json!({"input_tokens":100,"cache_read_input_tokens":0}));
        tap.merge_usage(&serde_json::json!({"input_tokens":20,"cache_read_input_tokens":80}));
        tap.merge_usage(&serde_json::json!({"input_tokens":0,"cache_read_input_tokens":0}));
        assert_eq!((tap.input_tokens, tap.cache_read_tokens), (20, 80));
    }

    #[test]
    fn sse_tap_extracts_error_event() {
        let mut tap = AnthropicSseUsageTap::default();
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_err\",\"usage\":{\"input_tokens\":0,\"output_tokens\":0}}}\n\n",
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow rate limit\"}}\n\n",
        );
        for chunk in sse.as_bytes().chunks(13) {
            tap.push(chunk);
        }
        tap.finish();
        assert_eq!(tap.error_message.as_deref(), Some("slow rate limit"));
    }

    #[test]
    fn session_sync_incremental_and_dedup_against_gateway() {
        let (conn, dir) = temp_db("sync");
        let projects = dir.join("projects");
        let proj = projects.join("C--repo-demo");
        fs::create_dir_all(&proj).unwrap();
        let jsonl = proj.join("sess-1.jsonl");

        // 先模拟网关已经入库 msg_gw_1
        let now = now_millis();
        insert_record(
            &conn,
            &RecordInput {
                id: "gw:1".into(),
                source: "gateway".into(),
                created_at: now,
                profile: "work".into(),
                card_id: "c1".into(),
                card_name: "主卡".into(),
                model: "claude-sonnet-4-6".into(),
                protocol: "anthropic".into(),
                project: "C:\\repo\\demo".into(),
                session_id: String::new(),
                message_id: "msg_gw_1".into(),
                input_tokens: 1000,
                output_tokens: 200,
                cache_read_tokens: 500,
                cache_creation_tokens: 0,
                cache_creation_1h_tokens: 0,
                status_code: 200,
                latency_ms: 850,
                first_token_ms: Some(210),
                is_streaming: true,
                is_classifier: false,
                error_message: None,
            },
        )
        .unwrap();

        let ts_iso = DateTime::from_timestamp_millis(now).unwrap().to_rfc3339();
        {
            let mut f = File::create(&jsonl).unwrap();
            // 这条 message_id 与网关重复，应被跳过
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"timestamp\":\"{ts_iso}\",\"cwd\":\"C:\\\\repo\\\\demo\",\"sessionId\":\"sess-1\",\"message\":{{\"id\":\"msg_gw_1\",\"model\":\"cl-claude-c1--claude-sonnet-4-6\",\"stop_reason\":\"end_turn\",\"usage\":{{\"input_tokens\":1000,\"output_tokens\":200,\"cache_read_input_tokens\":500}}}}}}"
            )
            .unwrap();
            // 这条是直连官方的新消息，先写中间快照再写终态，应只落一条终态
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"timestamp\":\"{ts_iso}\",\"cwd\":\"C:\\\\repo\\\\demo\",\"sessionId\":\"sess-1\",\"message\":{{\"id\":\"msg_dir_1\",\"model\":\"claude-opus-4-6\",\"stop_reason\":null,\"usage\":{{\"input_tokens\":400,\"output_tokens\":5}}}}}}"
            )
            .unwrap();
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"timestamp\":\"{ts_iso}\",\"cwd\":\"C:\\\\repo\\\\demo\",\"sessionId\":\"sess-1\",\"message\":{{\"id\":\"msg_dir_1\",\"model\":\"claude-opus-4-6\",\"stop_reason\":\"end_turn\",\"usage\":{{\"input_tokens\":400,\"output_tokens\":88,\"cache_read_input_tokens\":100}}}}}}"
            )
            .unwrap();
        }

        let roots = vec![(projects.clone(), "work".into(), "".into(), "".into())];
        let cards = HashMap::from([("c1".into(), "主卡".into())]);
        let r1 = sync_session_roots(&conn, &roots, &cards).unwrap();
        assert_eq!(r1.imported, 1);
        assert_eq!(r1.skipped, 1);

        // 再同步一次，无新增
        let r2 = sync_session_roots(&conn, &roots, &cards).unwrap();
        assert_eq!(r2.imported, 0);

        // 追加一条新消息，增量导入
        {
            let mut f = fs::OpenOptions::new().append(true).open(&jsonl).unwrap();
            writeln!(
                f,
                "{{\"type\":\"assistant\",\"timestamp\":\"{ts_iso}\",\"cwd\":\"C:\\\\repo\\\\demo\",\"sessionId\":\"sess-1\",\"message\":{{\"id\":\"msg_dir_2\",\"model\":\"gpt-5.4\",\"stop_reason\":\"end_turn\",\"usage\":{{\"input_tokens\":300,\"output_tokens\":50}}}}}}"
            )
            .unwrap();
        }
        let r3 = sync_session_roots(&conn, &roots, &cards).unwrap();
        assert_eq!(r3.imported, 1);

        let dash = query_dashboard(&conn, &UsageFilter::default()).unwrap();
        assert_eq!(dash.overview.total_requests, 3);
        assert_eq!(dash.overview.output_tokens, 200 + 88 + 50);
        assert_eq!(dash.by_model.len(), 3);

        // 修改价格后重算
        save_model_price(
            &conn,
            &ModelPrice {
                model_id: "gpt-5.4".into(),
                display_name: "GPT-5.4 Custom".into(),
                input_per_million: 10.0,
                output_per_million: 100.0,
                cache_read_per_million: 0.0,
                cache_creation_per_million: 0.0,
                is_custom: true,
            },
        )
        .unwrap();
        let logs = query_logs(
            &conn,
            &UsageFilter { model: Some("gpt-5.4".into()), ..Default::default() },
            10,
            0,
        )
        .unwrap();
        assert_eq!(logs.total, 1);
        // 300/1e6*10 + 50/1e6*100 = 0.003 + 0.005 = 0.008
        assert!((logs.items[0].cost_usd - 0.008).abs() < 1e-9);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn attribution_resolver_uses_gateway_logs_and_unique_card_models() {
        let mut r = AttributionResolver::default();
        r.card_names.insert("opencode".into(), "OpenCode".into());
        r.card_names.insert("ag1".into(), "Antigravity 主卡".into());
        r.card_names.insert("ag2".into(), "Antigravity 备卡".into());

        // deepseek 仅在 opencode 卡中，且 opencode 与 antigravity 两个 profile 都用到了 opencode 卡
        r.model_to_cards.insert("deepseek-v4.1-flash".into(), vec!["opencode".into()]);
        r.card_to_profiles.insert("opencode".into(), vec!["opencode".into(), "antigravity".into()]);

        // gemini-4-neon-high 同时在 ag1/ag2，但两张卡都只在 antigravity 环境使用
        r.model_to_cards.insert("gemini-4-neon-high".into(), vec!["ag1".into(), "ag2".into()]);
        r.card_to_profiles.insert("ag1".into(), vec!["antigravity".into()]);
        r.card_to_profiles.insert("ag2".into(), vec!["antigravity".into()]);

        // 网关日志命中某条精确记录
        let ts = 1_795_900_000_000i64;
        r.gw_log_index
            .insert("gemini-4-neon-high".into(), vec![(ts + 3_000, "antigravity".into(), "ag2".into())]);

        // 1. 网关日志 ±15s 命中 → 精准还原环境与卡
        let (m, prof, cid, cname) = r.resolve("gemini-4-neon-high", ts, "共享历史", "", "");
        assert_eq!(m, "gemini-4-neon-high");
        assert_eq!(prof, "antigravity");
        assert_eq!(cid, "ag2");
        assert_eq!(cname, "Antigravity 备卡");

        // 2. 超出日志时间窗口 → 多张卡同属唯一环境，还原环境，卡不乱猜
        let (_, prof2, cid2, _) = r.resolve("gemini-4-neon-high", ts + 120_000, "共享历史", "", "");
        assert_eq!(prof2, "antigravity");
        assert_eq!(cid2, "");

        // 3. 唯一卡拥有模型，但多环境共用该卡 → 还原卡，环境不乱猜
        let (_, prof3, cid3, cname3) = r.resolve("deepseek-v4.1-flash", ts + 120_000, "共享历史", "", "");
        assert_eq!(prof3, "共享历史");
        assert_eq!(cid3, "opencode");
        assert_eq!(cname3, "OpenCode");
    }

    #[test]
    fn rename_profile_updates_records_and_matching_cursors_only() {
        let (conn, dir) = temp_db("rename");
        let agents = dir.join("Agents");
        let old_dir = agents.join("work");
        let new_dir = agents.join("work-main");
        let sibling_dir = agents.join("work-2");

        let now = now_millis();
        for (id, prof) in [("gw:1", "work"), ("gw:2", "work-2")] {
            insert_record(
                &conn,
                &RecordInput {
                    id: id.into(),
                    source: "gateway".into(),
                    created_at: now,
                    profile: prof.into(),
                    card_id: "c1".into(),
                    card_name: "主卡".into(),
                    model: "claude-sonnet-4-6".into(),
                    protocol: "anthropic".into(),
                    project: "C:\\repo".into(),
                    session_id: String::new(),
                    message_id: id.into(),
                    input_tokens: 100,
                    output_tokens: 50,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                    cache_creation_1h_tokens: 0,
                    status_code: 200,
                    latency_ms: 100,
                    first_token_ms: None,
                    is_streaming: true,
                    is_classifier: false,
                    error_message: None,
                },
            )
            .unwrap();
        }

        let old_fp = old_dir.join("projects\\p1\\s1.jsonl").to_string_lossy().to_string();
        let sib_fp = sibling_dir.join("projects\\p1\\s2.jsonl").to_string_lossy().to_string();
        for fp in [&old_fp, &sib_fp] {
            conn.execute(
                "INSERT INTO session_sync_cursor (file_path, last_modified, byte_offset, tail_fingerprint, last_synced_at)
                 VALUES (?1, 1, 42, 'abcd', 1)",
                params![fp],
            )
            .unwrap();
        }

        rename_profile_in_conn(&conn, "work", "work-main", &old_dir, &new_dir).unwrap();

        let p1: String = conn.query_row("SELECT profile FROM usage_records WHERE id = 'gw:1'", [], |r| r.get(0)).unwrap();
        let p2: String = conn.query_row("SELECT profile FROM usage_records WHERE id = 'gw:2'", [], |r| r.get(0)).unwrap();
        assert_eq!(p1, "work-main");
        assert_eq!(p2, "work-2");

        let cursors = load_cursors(&conn).unwrap();
        let expected_new_fp = new_dir.join("projects\\p1\\s1.jsonl").to_string_lossy().to_string();
        assert!(cursors.contains_key(&expected_new_fp));
        assert!(!cursors.contains_key(&old_fp));
        assert!(cursors.contains_key(&sib_fp), "同前缀兄弟目录不受影响");

        let _ = fs::remove_dir_all(dir);
    }
}
