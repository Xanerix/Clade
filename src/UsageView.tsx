import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ask, save } from "@tauri-apps/plugin-dialog";
import { AnimatePresence, motion } from "motion/react";
import { createDirectionalVariants, type SlideMotion } from "./motion";
import {
  CloseIcon,
  DownloadIcon,
  PlusIcon,
  RefreshIcon,
  SearchIcon,
  TagIcon,
} from "./icons";
import { ModalDialog, SegControl } from "./ui";
import type {
  ModelPrice,
  SyncSummary,
  UsageBreakdownRow,
  UsageDashboard,
  UsageFilter,
  UsageLogRow,
  UsageLogsPage,
  UsageTrendPoint,
} from "./types";

type RangeKey = "today" | "7d" | "30d" | "all";
type TrendMetric = "tokens" | "hitRate" | "cost" | "requests";
type BreakdownDim = "model" | "card" | "profile" | "project";

const PAGE_SIZE = 50;

function computeRowHitRate(input: number, cacheRead: number, cacheCreation: number): number | null {
  const denom = input + cacheRead + cacheCreation;
  if (denom <= 0) return null;
  return cacheRead / denom;
}

function fmtHitRate(rate: number | null): string {
  if (rate === null || !Number.isFinite(rate)) return "—";
  return `${(rate * 100).toFixed(1)}%`;
}

function computeRangeBounds(range: RangeKey): { startMs: number | null; endMs: number | null } {
  if (range === "all") return { startMs: null, endMs: null };
  const now = new Date();
  if (range === "today") {
    const start = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
    return { startMs: start, endMs: now.getTime() + 1 };
  }
  const days = range === "7d" ? 7 : 30;
  const start = new Date(now.getFullYear(), now.getMonth(), now.getDate() - (days - 1)).getTime();
  return { startMs: start, endMs: now.getTime() + 1 };
}

function fmtTokens(n: number): string {
  if (n >= 1_000_000_000) return `${(n / 1_000_000_000).toFixed(2)}B`;
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}K`;
  return String(n);
}

function fmtInt(n: number): string {
  return n.toLocaleString("zh-CN");
}

function fmtUsd(v: number): string {
  if (!Number.isFinite(v) || v <= 0) return "$0.00";
  if (v < 0.01) return `$${v.toFixed(4)}`;
  if (v < 10) return `$${v.toFixed(3)}`;
  return `$${v.toFixed(2)}`;
}

function fmtLatency(ms: number): string {
  if (!ms) return "—";
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`;
  return `${ms}ms`;
}

function fmtTime(ms: number): string {
  const d = new Date(ms);
  const pad = (x: number) => String(x).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

function shortProject(p: string): string {
  if (!p) return "—";
  const clean = p.replace(/[\\/]+$/, "");
  const parts = clean.split(/[\\/]/);
  return parts[parts.length - 1] || p;
}

function sourceLabel(src: string): string {
  return src === "gateway" ? "网关" : "日志";
}

function shortBucketLabel(bucket: string, granularity: string): string {
  if (granularity === "hour") return bucket.slice(6, 11); // HH:00
  return bucket.slice(5); // MM-DD
}

/** 单轴趋势柱状图（tokens 按四类堆叠，cost / requests 单色柱，含悬浮十字准星与提示浮层） */
function TrendChart({
  data,
  granularity,
  metric,
}: {
  data: UsageTrendPoint[];
  granularity: string;
  metric: TrendMetric;
}) {
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const wrapRef = useRef<HTMLDivElement>(null);

  const width = 760;
  const height = 220;
  const padL = 56;
  const padR = 16;
  const padT = 14;
  const padB = 30;
  const plotW = width - padL - padR;
  const plotH = height - padT - padB;

  const maxVal = useMemo(() => {
    if (metric === "hitRate") return 1;
    let m = 0;
    for (const d of data) {
      const v = metric === "tokens" ? d.totalTokens : metric === "cost" ? d.costUsd : d.requests;
      if (v > m) m = v;
    }
    return m > 0 ? m : 1;
  }, [data, metric]);

  const ticks = useMemo(() => [0, 0.25, 0.5, 0.75, 1].map((r) => r * maxVal), [maxVal]);

  const slotW = data.length > 0 ? plotW / data.length : plotW;

  // 缓存命中率折线路径（只连接有请求的桶，避免空桶把折线拉回 0%；须位于所有条件返回之前）
  const hitRateSegments = useMemo(() => {
    if (metric !== "hitRate" || data.length === 0) return [];
    const segs: { pts: { x: number; y: number; idx: number }[] }[] = [];
    let cur: { x: number; y: number; idx: number }[] = [];
    data.forEach((d, idx) => {
      const hasInput = d.inputTokens + d.cacheReadTokens + d.cacheCreationTokens > 0;
      if (hasInput) {
        const cx = padL + (idx + 0.5) * slotW;
        const cy = padT + plotH - Math.max(0, Math.min(1, d.cacheHitRate)) * plotH;
        cur.push({ x: cx, y: cy, idx });
      } else if (cur.length > 0) {
        segs.push({ pts: cur });
        cur = [];
      }
    });
    if (cur.length > 0) segs.push({ pts: cur });
    return segs;
  }, [data, metric, padL, padT, plotH, slotW]);

  if (data.length === 0) {
    return <div className="usage-empty">当前筛选范围内暂无趋势数据</div>;
  }

  const barW = Math.max(4, Math.min(28, slotW * 0.62));
  const labelStep = Math.max(1, Math.ceil(data.length / 8));
  const hovered = hoverIdx !== null ? data[hoverIdx] : null;

  const fmtTick = (v: number) => {
    if (metric === "hitRate") return `${Math.round(v * 100)}%`;
    if (metric === "cost") return v === 0 ? "$0" : fmtUsd(v);
    if (metric === "requests") return fmtInt(Math.round(v));
    return fmtTokens(Math.round(v));
  };

  return (
    <div className="usage-chart-wrap" ref={wrapRef} onMouseLeave={() => setHoverIdx(null)}>
      {metric === "tokens" && (
        <div className="usage-legend" aria-label="图例">
          <span className="usage-legend-item">
            <i className="usage-swatch" style={{ background: "var(--viz-1)" }} />
            输入
          </span>
          <span className="usage-legend-item">
            <i className="usage-swatch" style={{ background: "var(--viz-2)" }} />
            输出
          </span>
          <span className="usage-legend-item">
            <i className="usage-swatch" style={{ background: "var(--viz-3)" }} />
            缓存读取
          </span>
          <span className="usage-legend-item">
            <i className="usage-swatch" style={{ background: "var(--viz-4)" }} />
            缓存写入
          </span>
        </div>
      )}

      <svg className="usage-svg" viewBox={`0 0 ${width} ${height}`} role="img" aria-label="用量趋势图">
        {/* 水平网格与 Y 轴刻度 */}
        {ticks.map((t, i) => {
          const y = padT + plotH - (t / maxVal) * plotH;
          return (
            <g key={i}>
              <line
                x1={padL}
                y1={y}
                x2={width - padR}
                y2={y}
                className={i === 0 ? "usage-axis-base" : "usage-grid-line"}
              />
              <text x={padL - 8} y={y + 4} textAnchor="end" className="usage-axis-lbl">
                {fmtTick(t)}
              </text>
            </g>
          );
        })}

        {/* 悬浮纵线 */}
        {hoverIdx !== null && (
          <line
            x1={padL + (hoverIdx + 0.5) * slotW}
            y1={padT}
            x2={padL + (hoverIdx + 0.5) * slotW}
            y2={padT + plotH}
            className="usage-crosshair"
          />
        )}

        {/* 柱子或折线 */}
        {metric === "hitRate" &&
          hitRateSegments.map((seg, si) => {
            const pathD = seg.pts.map((p, pi) => `${pi === 0 ? "M" : "L"}${p.x.toFixed(1)},${p.y.toFixed(1)}`).join(" ");
            return (
              <g key={si}>
                {seg.pts.length >= 2 && (
                  <path d={pathD} fill="none" stroke="var(--viz-3)" strokeWidth={2.2} strokeLinejoin="round" />
                )}
                {seg.pts.map((p) => (
                  <circle
                    key={p.idx}
                    cx={p.x}
                    cy={p.y}
                    r={hoverIdx === p.idx ? 5.5 : 3.5}
                    fill="var(--viz-3)"
                    stroke="var(--canvas)"
                    strokeWidth={2}
                  />
                ))}
              </g>
            );
          })}

        {data.map((d, idx) => {
          const cx = padL + (idx + 0.5) * slotW;
          const x = cx - barW / 2;
          const isHover = hoverIdx === idx;

          let bars: React.ReactNode = null;
          if (metric === "tokens") {
            const segs = [
              { val: d.inputTokens, color: "var(--viz-1)" },
              { val: d.outputTokens, color: "var(--viz-2)" },
              { val: d.cacheReadTokens, color: "var(--viz-3)" },
              { val: d.cacheCreationTokens, color: "var(--viz-4)" },
            ].filter((s) => s.val > 0);
            const totalH = (d.totalTokens / maxVal) * plotH;
            if (totalH > 0 && segs.length > 0) {
              const barTop = Math.max(padT, padT + plotH - Math.max(2, totalH));
              const barH = padT + plotH - barTop;
              const rx = Math.min(3, barW / 2);
              const ry = Math.min(3, barH);
              const clipId = `bar-clip-${idx}`;
              let curY = padT + plotH;
              bars = (
                <g opacity={hoverIdx === null || isHover ? 1 : 0.45}>
                  <defs>
                    <clipPath id={clipId}>
                      <path
                        d={`M${x},${barTop + ry} Q${x},${barTop} ${x + rx},${barTop} H${x + barW - rx} Q${x + barW},${barTop} ${x + barW},${barTop + ry} V${padT + plotH} H${x} Z`}
                      />
                    </clipPath>
                  </defs>
                  <g clipPath={`url(#${clipId})`}>
                    {segs.map((s, si) => {
                      const isLast = si === segs.length - 1;
                      const h = isLast ? Math.max(0, curY - barTop) : (s.val / d.totalTokens) * barH;
                      const y = curY - h;
                      curY = y;
                      return (
                        <rect
                          key={si}
                          x={x}
                          y={y}
                          width={barW}
                          height={h + 0.5}
                          fill={s.color}
                        />
                      );
                    })}
                  </g>
                </g>
              );
            }
          } else if (metric !== "hitRate") {
            const val = metric === "cost" ? d.costUsd : d.requests;
            const h = val > 0 ? Math.max(2, (val / maxVal) * plotH) : 0;
            const color = metric === "cost" ? "var(--viz-2)" : "var(--viz-1)";
            const topY = padT + plotH - h;
            const r = Math.min(3, h);
            bars =
              h > 0 ? (
                <path
                  d={`M${x},${topY + r} Q${x},${topY} ${x + Math.min(3, barW / 2)},${topY} H${x + barW - Math.min(3, barW / 2)} Q${x + barW},${topY} ${x + barW},${topY + r} V${padT + plotH} H${x} Z`}
                  fill={color}
                  opacity={hoverIdx === null || isHover ? 1 : 0.45}
                />
              ) : null;
          }

          return (
            <g key={d.bucket}>
              {bars}
              {/* 放大命中区，方便悬浮检查 */}
              <rect
                x={padL + idx * slotW}
                y={padT}
                width={slotW}
                height={plotH}
                fill="transparent"
                onMouseEnter={() => setHoverIdx(idx)}
              />
              {(idx % labelStep === 0 || idx === data.length - 1) && (
                <text x={cx} y={height - 8} textAnchor="middle" className="usage-axis-lbl">
                  {shortBucketLabel(d.bucket, granularity)}
                </text>
              )}
            </g>
          );
        })}
      </svg>

      {hovered && hoverIdx !== null && (
        <div
          className="usage-tooltip"
          style={{
            left: `${Math.min(76, Math.max(4, ((hoverIdx + 0.5) / data.length) * 100 - 10))}%`,
          }}
        >
          <div className="usage-tt-title mono">{hovered.bucket}</div>
          <div className="usage-tt-row">
            <span>请求</span>
            <span className="mono">{fmtInt(hovered.requests)}</span>
          </div>
          <div className="usage-tt-row">
            <span>总 Token</span>
            <span className="mono">{fmtTokens(hovered.totalTokens)}</span>
          </div>
          <div className="usage-tt-row">
            <span>输入 / 输出</span>
            <span className="mono">
              {fmtTokens(hovered.inputTokens)} / {fmtTokens(hovered.outputTokens)}
            </span>
          </div>
          <div className="usage-tt-row">
            <span>缓存读 / 写</span>
            <span className="mono">
              {fmtTokens(hovered.cacheReadTokens)} / {fmtTokens(hovered.cacheCreationTokens)}
            </span>
          </div>
          <div className="usage-tt-row">
            <span>缓存命中率</span>
            <span className="mono">
              {fmtHitRate(
                computeRowHitRate(hovered.inputTokens, hovered.cacheReadTokens, hovered.cacheCreationTokens),
              )}
            </span>
          </div>
          <div className="usage-tt-row">
            <span>估算费用</span>
            <span className="mono">{fmtUsd(hovered.costUsd)}</span>
          </div>
        </div>
      )}
    </div>
  );
}

/** 价格管理弹窗 */
function PricingModal({
  onClose,
  onChanged,
  onToast,
}: {
  onClose: () => void;
  onChanged: () => void;
  onToast: (text: string, bad?: boolean) => void;
}) {
  const [prices, setPrices] = useState<ModelPrice[]>([]);
  const [query, setQuery] = useState("");
  const [loading, setLoading] = useState(true);
  const [editing, setEditing] = useState<ModelPrice | null>(null);
  const [saving, setSaving] = useState(false);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const list = await invoke<ModelPrice[]>("list_model_prices");
      setPrices(list);
    } catch (e) {
      onToast(String(e), true);
    } finally {
      setLoading(false);
    }
  }, [onToast]);

  useEffect(() => {
    void load();
  }, [load]);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return prices;
    return prices.filter(
      (p) => p.modelId.toLowerCase().includes(q) || p.displayName.toLowerCase().includes(q),
    );
  }, [prices, query]);

  const saveEdit = async () => {
    if (!editing) return;
    setSaving(true);
    try {
      await invoke("save_model_price", { price: editing });
      onToast(`已保存 ${editing.modelId} 单价并重算历史费用`);
      setEditing(null);
      await load();
      onChanged();
    } catch (e) {
      onToast(String(e), true);
    } finally {
      setSaving(false);
    }
  };

  const resetOrDelete = async (p: ModelPrice) => {
    try {
      await invoke("delete_model_price", { modelId: p.modelId });
      onToast(`已重置 ${p.modelId} 并重算历史费用`);
      await load();
      onChanged();
    } catch (e) {
      onToast(String(e), true);
    }
  };

  return (
    <ModalDialog label="模型单价表" onClose={onClose}>
      <div className="modal-card usage-price-modal">
        <div className="mc-head flat">
          <div className="mc-top">
            <div>
              <h2 className="mc-title">模型单价表（USD / 百万 Token）</h2>
              <p className="mc-sub">修改或新增单价后会自动重算历史估算费用；匹配时会自动剥离网关前缀、日期与思考档位后缀。</p>
            </div>
            <button type="button" className="btn-circle" aria-label="关闭" onClick={onClose}>
              <CloseIcon />
            </button>
          </div>
          <div className="usage-price-bar">
            <div className="usage-search-box">
              <SearchIcon className="ui-icon-sm" />
              <input
                type="text"
                placeholder="筛选模型 ID 或名称…"
                value={query}
                onChange={(e) => setQuery(e.target.value)}
              />
            </div>
            <button
              type="button"
              className="btn btn-primary btn-sm"
              onClick={() =>
                setEditing({
                  modelId: "",
                  displayName: "",
                  inputPerMillion: 0,
                  outputPerMillion: 0,
                  cacheReadPerMillion: 0,
                  cacheCreationPerMillion: 0,
                  isCustom: true,
                })
              }
            >
              <PlusIcon className="ui-icon-sm" />
              <span>新增模型价格</span>
            </button>
          </div>
        </div>

        <div className="mc-body usage-price-body">
          {editing && (
            <div className="usage-price-editor">
              <div className="field-2">
                <div className="field">
                  <label>模型 ID（用于匹配）</label>
                  <input
                    className="mono"
                    value={editing.modelId}
                    placeholder="如 claude-sonnet-4-6"
                    onChange={(e) => setEditing({ ...editing, modelId: e.target.value })}
                  />
                </div>
                <div className="field">
                  <label>显示名称</label>
                  <input
                    value={editing.displayName}
                    placeholder="如 Claude Sonnet 4.6"
                    onChange={(e) => setEditing({ ...editing, displayName: e.target.value })}
                  />
                </div>
              </div>
              <div className="usage-price-grid4">
                <div className="field">
                  <label>输入 ($/1M)</label>
                  <input
                    type="number"
                    step="0.01"
                    min="0"
                    className="mono"
                    value={editing.inputPerMillion}
                    onChange={(e) => setEditing({ ...editing, inputPerMillion: Number(e.target.value) || 0 })}
                  />
                </div>
                <div className="field">
                  <label>输出 ($/1M)</label>
                  <input
                    type="number"
                    step="0.01"
                    min="0"
                    className="mono"
                    value={editing.outputPerMillion}
                    onChange={(e) => setEditing({ ...editing, outputPerMillion: Number(e.target.value) || 0 })}
                  />
                </div>
                <div className="field">
                  <label>缓存读 ($/1M)</label>
                  <input
                    type="number"
                    step="0.001"
                    min="0"
                    className="mono"
                    value={editing.cacheReadPerMillion}
                    onChange={(e) => setEditing({ ...editing, cacheReadPerMillion: Number(e.target.value) || 0 })}
                  />
                </div>
                <div className="field">
                  <label>缓存写 ($/1M)</label>
                  <input
                    type="number"
                    step="0.01"
                    min="0"
                    className="mono"
                    value={editing.cacheCreationPerMillion}
                    onChange={(e) => setEditing({ ...editing, cacheCreationPerMillion: Number(e.target.value) || 0 })}
                  />
                </div>
              </div>
              <div className="usage-price-ed-actions">
                <button type="button" className="btn btn-sm" onClick={() => setEditing(null)}>
                  取消
                </button>
                <button
                  type="button"
                  className="btn btn-primary btn-sm"
                  disabled={saving || !editing.modelId.trim()}
                  onClick={() => void saveEdit()}
                >
                  {saving ? "保存中…" : "保存并重算"}
                </button>
              </div>
            </div>
          )}

          {loading ? (
            <div className="usage-empty">加载价格表…</div>
          ) : (
            <div className="usage-table-wrap">
              <table className="usage-table">
                <thead>
                  <tr>
                    <th>模型 ID</th>
                    <th>输入</th>
                    <th>输出</th>
                    <th>缓存读</th>
                    <th>缓存写</th>
                    <th className="num">操作</th>
                  </tr>
                </thead>
                <tbody>
                  {filtered.map((p) => (
                    <tr key={p.modelId}>
                      <td>
                        <div className="mono usage-cell-main">{p.modelId}</div>
                        <div className="usage-cell-sub">
                          {p.displayName}
                          {p.isCustom && <span className="usage-chip custom">自定义</span>}
                        </div>
                      </td>
                      <td className="mono">${p.inputPerMillion}</td>
                      <td className="mono">${p.outputPerMillion}</td>
                      <td className="mono">${p.cacheReadPerMillion}</td>
                      <td className="mono">${p.cacheCreationPerMillion}</td>
                      <td className="num">
                        <div className="usage-row-ops">
                          <button type="button" className="btn btn-ghost btn-sm" onClick={() => setEditing({ ...p })}>
                            编辑
                          </button>
                          {p.isCustom && (
                            <button
                              type="button"
                              className="btn btn-ghost btn-sm"
                              onClick={() => void resetOrDelete(p)}
                            >
                              重置
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>
      </div>
    </ModalDialog>
  );
}

export default function UsageView({
  getViewMotion,
  onToast,
}: {
  getViewMotion: () => SlideMotion;
  onToast: (text: string, bad?: boolean) => void;
}) {
  const viewMotion = useMemo(() => createDirectionalVariants(getViewMotion), [getViewMotion]);
  const [range, setRange] = useState<RangeKey>("7d");
  const [profileFilter, setProfileFilter] = useState("");
  const [cardFilter, setCardFilter] = useState("");
  const [modelFilter, setModelFilter] = useState("");
  const [sourceFilter, setSourceFilter] = useState("");
  const [includeClassifier, setIncludeClassifier] = useState(true);
  const [onlyErrors, setOnlyErrors] = useState(false);
  const [searchText, setSearchText] = useState("");

  const [trendMetric, setTrendMetric] = useState<TrendMetric>("tokens");
  const [dim, setDim] = useState<BreakdownDim>("model");
  const [page, setPage] = useState(0);

  const [dashboard, setDashboard] = useState<UsageDashboard | null>(null);
  const [logs, setLogs] = useState<UsageLogsPage>({ total: 0, items: [] });
  const [syncing, setSyncing] = useState(false);
  const [priceModalOpen, setPriceModalOpen] = useState(false);
  const [expandedRow, setExpandedRow] = useState<UsageLogRow | null>(null);

  const filter = useMemo<UsageFilter>(() => {
    const { startMs, endMs } = computeRangeBounds(range);
    return {
      startMs,
      endMs,
      profile: profileFilter || null,
      cardId: cardFilter || null,
      model: modelFilter || null,
      source: sourceFilter || null,
      includeClassifier,
      onlyErrors,
      search: searchText.trim() || null,
    };
  }, [range, profileFilter, cardFilter, modelFilter, sourceFilter, includeClassifier, onlyErrors, searchText]);

  const fetchData = useCallback(
    async (f: UsageFilter, pageIdx: number) => {
      try {
        const [dash, logPage] = await Promise.all([
          invoke<UsageDashboard>("get_usage_dashboard", { filter: f }),
          invoke<UsageLogsPage>("get_usage_logs", {
            filter: f,
            limit: PAGE_SIZE,
            offset: pageIdx * PAGE_SIZE,
          }),
        ]);
        setDashboard(dash);
        setLogs(logPage);
      } catch (e) {
        onToast(`加载用量失败：${String(e)}`, true);
      }
    },
    [onToast],
  );

  // 首次打开页面先立刻展示现有数据，再在后台静默同步会话日志（不把按钮置灰闪烁）
  const syncedOnceRef = useRef(false);
  const syncInFlightRef = useRef(false);
  const runSync = useCallback(
    async (silent: boolean) => {
      if (syncInFlightRef.current) return;
      syncInFlightRef.current = true;
      if (!silent) setSyncing(true);
      try {
        const res = await invoke<SyncSummary>("sync_usage_sessions");
        if (!silent) {
          onToast(`已扫描 ${res.filesScanned} 个会话文件，新增 ${res.imported} 条记录`);
        }
        if (!silent || res.imported > 0) {
          await fetchData(filter, page);
        }
      } catch (e) {
        if (!silent) {
          onToast(`同步会话日志失败：${String(e)}`, true);
        }
      } finally {
        syncInFlightRef.current = false;
        if (!silent) setSyncing(false);
      }
    },
    [fetchData, filter, onToast, page],
  );

  useEffect(() => {
    void fetchData(filter, page);
    if (!syncedOnceRef.current) {
      syncedOnceRef.current = true;
      void runSync(true);
    }
  }, [fetchData, filter, page, runSync]);

  // 筛选条件改变时回到第一页
  useEffect(() => {
    setPage(0);
  }, [range, profileFilter, cardFilter, modelFilter, sourceFilter, includeClassifier, onlyErrors, searchText]);

  const handleExport = async () => {
    try {
      const target = await save({
        title: "导出用量明细 CSV",
        defaultPath: `clade-usage-${new Date().toISOString().slice(0, 10)}.csv`,
        filters: [{ name: "CSV 表格", extensions: ["csv"] }],
      });
      if (!target) return;
      const count = await invoke<number>("export_usage_csv", { filter, path: target });
      onToast(`已导出 ${count} 条明细至 ${target}`);
    } catch (e) {
      onToast(`导出失败：${String(e)}`, true);
    }
  };

  const handleClear = async () => {
    const ok = await ask("清空后将删除所有本地网关记录并重置会话日志游标（下次同步会重新扫描现有会话文件），模型单价设置会保留。", {
      title: "清空用量记录？",
      kind: "warning",
      okLabel: "确认清空",
      cancelLabel: "取消",
    });
    if (!ok) return;
    try {
      await invoke("clear_usage_records");
      onToast("已清空用量记录");
      await fetchData(filter, 0);
      setPage(0);
    } catch (e) {
      onToast(String(e), true);
    }
  };

  const ov = dashboard?.overview;
  const breakdownRows: UsageBreakdownRow[] = useMemo(() => {
    if (!dashboard) return [];
    switch (dim) {
      case "model":
        return dashboard.byModel;
      case "card":
        return dashboard.byCard;
      case "profile":
        return dashboard.byProfile;
      case "project":
        return dashboard.byProject;
    }
  }, [dashboard, dim]);

  const totalPages = Math.max(1, Math.ceil(logs.total / PAGE_SIZE));

  return (
    <div className="usage-scroll">
      <div className="usage-inner">
        {/* 顶栏：标题 + 时间范围 + 快捷操作 */}
        <motion.div className="usage-head" variants={viewMotion.indexed} custom={0}>
          <h1 className="usage-title serif">用量记录</h1>
          <div className="usage-head-actions">
            <SegControl<RangeKey>
              value={range}
              onChange={setRange}
              options={[
                { value: "today", label: "今日" },
                { value: "7d", label: "7 天" },
                { value: "30d", label: "30 天" },
                { value: "all", label: "全部" },
              ]}
            />
            <button
              type="button"
              className="btn btn-sm"
              disabled={syncing}
              onClick={() => void runSync(false)}
              title="增量扫描 ~/.claude 与各环境会话日志并刷新"
            >
              <RefreshIcon className={`ui-icon-sm ${syncing ? "spin" : ""}`} />
              <span className="usage-sync-lbl">
                <span className="usage-sync-sizer" aria-hidden="true">同步日志</span>
                <span className="usage-sync-sizer" aria-hidden="true">同步中…</span>
                <span className="usage-sync-text">{syncing ? "同步中…" : "同步日志"}</span>
              </span>
            </button>
            <button type="button" className="btn btn-sm" onClick={() => setPriceModalOpen(true)}>
              <TagIcon className="ui-icon-sm" />
              <span>模型单价</span>
            </button>
            <button type="button" className="btn btn-sm" onClick={() => void handleExport()}>
              <DownloadIcon className="ui-icon-sm" />
              <span>导出 CSV</span>
            </button>
          </div>
        </motion.div>

        {/* 统一筛选条（位于所有图表上方） */}
        <motion.div className="usage-filters" variants={viewMotion.indexed} custom={1}>
          <select
            className="usage-sel-profile"
            aria-label="按环境筛选"
            value={profileFilter}
            onChange={(e) => setProfileFilter(e.target.value)}
          >
            <option value="">全部环境</option>
            {(dashboard?.availableProfiles ?? []).map((p) => (
              <option key={p} value={p}>
                环境：{p}
              </option>
            ))}
          </select>

          <select
            className="usage-sel-card"
            aria-label="按模型卡筛选"
            value={cardFilter}
            onChange={(e) => setCardFilter(e.target.value)}
          >
            <option value="">全部模型卡</option>
            <option value="__none__">官方 / 未绑定卡</option>
            {(dashboard?.availableCards ?? []).map(([id, name]) => (
              <option key={id} value={id}>
                卡：{name}
              </option>
            ))}
          </select>

          <select
            className="usage-sel-model"
            aria-label="按模型筛选"
            value={modelFilter}
            onChange={(e) => setModelFilter(e.target.value)}
          >
            <option value="">全部模型</option>
            {(dashboard?.availableModels ?? []).map((m) => (
              <option key={m} value={m}>
                {m}
              </option>
            ))}
          </select>

          <select
            aria-label="按来源筛选"
            value={sourceFilter}
            onChange={(e) => setSourceFilter(e.target.value)}
          >
            <option value="">全部来源</option>
            <option value="gateway">聚合网关</option>
            <option value="session">会话日志</option>
          </select>

          <label className="usage-check">
            <input
              type="checkbox"
              checked={includeClassifier}
              onChange={(e) => setIncludeClassifier(e.target.checked)}
            />
            <span>含分类器</span>
          </label>

          <label className="usage-check">
            <input
              type="checkbox"
              checked={onlyErrors}
              onChange={(e) => setOnlyErrors(e.target.checked)}
            />
            <span>仅错误</span>
          </label>

          <div className="usage-search-box inline">
            <SearchIcon className="ui-icon-sm" />
            <input
              type="text"
              placeholder="搜模型 / 项目 / 错误…"
              value={searchText}
              onChange={(e) => setSearchText(e.target.value)}
            />
          </div>
        </motion.div>

        {/* 四联总览指标卡 */}
        <motion.div className="usage-kpis" variants={viewMotion.indexed} custom={2}>
          <div className="usage-kpi">
            <div className="usage-kpi-label">总消耗 Tokens</div>
            <div className="usage-kpi-val mono">{fmtTokens(ov?.totalTokens ?? 0)}</div>
          </div>

          <div className="usage-kpi">
            <div className="usage-kpi-label">估算费用（USD）</div>
            <div className="usage-kpi-val mono">{fmtUsd(ov?.totalCostUsd ?? 0)}</div>
          </div>

          <div className="usage-kpi">
            <div className="usage-kpi-label">缓存命中率</div>
            <div className="usage-kpi-val mono">{((ov?.cacheHitRate ?? 0) * 100).toFixed(1)}%</div>
          </div>

          <div className="usage-kpi">
            <div className="usage-kpi-label">请求数</div>
            <div className="usage-kpi-val mono">{fmtInt(ov?.totalRequests ?? 0)}</div>
          </div>
        </motion.div>

        {/* 趋势图卡片 */}
        <motion.section className="usage-panel" variants={viewMotion.indexed} custom={3}>
          <div className="usage-panel-head">
            <h2 className="usage-panel-title">消耗趋势</h2>
            <SegControl<TrendMetric>
              value={trendMetric}
              onChange={setTrendMetric}
              options={[
                { value: "tokens", label: "Tokens" },
                { value: "hitRate", label: "缓存命中率" },
                { value: "cost", label: "费用" },
                { value: "requests", label: "请求数" },
              ]}
            />
          </div>
          <TrendChart
            data={dashboard?.trend ?? []}
            granularity={dashboard?.granularity ?? "day"}
            metric={trendMetric}
          />
        </motion.section>

        {/* 多维度分组排行卡片 */}
        <motion.section className="usage-panel" variants={viewMotion.indexed} custom={4}>
          <div className="usage-panel-head">
            <h2 className="usage-panel-title">分组占比</h2>
            <SegControl<BreakdownDim>
              value={dim}
              onChange={setDim}
              options={[
                { value: "model", label: "按模型" },
                { value: "card", label: "按模型卡" },
                { value: "profile", label: "按环境" },
                { value: "project", label: "按项目" },
              ]}
            />
          </div>

          {breakdownRows.length === 0 ? (
            <div className="usage-empty">暂无分组统计数据</div>
          ) : (
            <div className="usage-table-wrap">
              <table className="usage-table">
                <thead>
                  <tr>
                    <th>{dim === "model" ? "模型" : dim === "card" ? "模型卡" : dim === "profile" ? "环境" : "项目"}</th>
                    <th className="num">请求</th>
                    <th className="num">输入</th>
                    <th className="num">输出</th>
                    <th className="num">缓存命中率</th>
                    <th className="num">占比</th>
                    <th className="num">估算费用</th>
                  </tr>
                </thead>
                <tbody>
                  {breakdownRows.map((row) => {
                    const pct = (row.share * 100).toFixed(1);
                    const hitRate = computeRowHitRate(row.inputTokens, row.cacheReadTokens, row.cacheCreationTokens);
                    const clickable = dim !== "project";
                    const handlePick = () => {
                      if (dim === "model") setModelFilter((v) => (v === row.key ? "" : row.key));
                      else if (dim === "card") setCardFilter((v) => (v === row.key ? "" : row.key));
                      else if (dim === "profile") setProfileFilter((v) => (v === row.key ? "" : row.key));
                    };
                    return (
                      <tr
                        key={row.key}
                        className={clickable ? "clickable" : ""}
                        onClick={clickable ? handlePick : undefined}
                        title={dim === "project" ? row.label : `点击按 ${row.label} 筛选`}
                      >
                        <td>
                          <div className="usage-bar-cell">
                            <span className={dim === "model" ? "mono usage-cell-main" : "usage-cell-main"}>
                              {dim === "project" ? shortProject(row.label) : row.label}
                            </span>
                            <div className="usage-share-track">
                              <div className="usage-share-fill" style={{ width: `${Math.max(1, row.share * 100)}%` }} />
                            </div>
                          </div>
                        </td>
                        <td className="num mono">
                          {fmtInt(row.requests)}
                          {row.errorRequests > 0 && <span className="usage-err-badge">{row.errorRequests} 错</span>}
                        </td>
                        <td className="num mono">{fmtTokens(row.inputTokens)}</td>
                        <td className="num mono">{fmtTokens(row.outputTokens)}</td>
                        <td className="num mono usage-hit-cell">{fmtHitRate(hitRate)}</td>
                        <td className="num mono">{pct}%</td>
                        <td className="num mono">{fmtUsd(row.costUsd)}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          )}
        </motion.section>

        {/* 请求明细日志表 */}
        <motion.section className="usage-panel" variants={viewMotion.indexed} custom={5}>
          <div className="usage-panel-head">
            <h2 className="usage-panel-title">请求明细</h2>
            <div className="usage-log-tools">
              <button type="button" className="btn btn-ghost btn-sm" onClick={() => void handleClear()}>
                清空记录
              </button>
            </div>
          </div>

          {logs.items.length === 0 ? (
            <div className="usage-empty">当前筛选条件下暂无明细记录</div>
          ) : (
            <>
              <div className="usage-table-wrap">
                <table className="usage-table logs">
                  <thead>
                    <tr>
                      <th>时间</th>
                      <th>来源</th>
                      <th>环境</th>
                      <th>模型卡</th>
                      <th>模型代号</th>
                      <th className="num">输入</th>
                      <th className="num">输出</th>
                      <th className="num">缓存命中率</th>
                      <th className="num">费用</th>
                      <th className="num">耗时</th>
                      <th className="num">状态</th>
                    </tr>
                  </thead>
                  <tbody>
                    {logs.items.map((row) => {
                      const bad = row.statusCode >= 400;
                      const hitRate = computeRowHitRate(row.inputTokens, row.cacheReadTokens, row.cacheCreationTokens);
                      return (
                        <tr
                          key={row.id}
                          className={`clickable ${bad ? "is-err" : ""}`}
                          onClick={() => setExpandedRow(row)}
                        >
                          <td className="mono usage-nowrap">{fmtTime(row.createdAt)}</td>
                          <td className="usage-nowrap">
                            <span className={`usage-chip ${row.source}`}>
                              {sourceLabel(row.source)}
                            </span>
                            {row.isClassifier && <span className="usage-chip cls">分类器</span>}
                          </td>
                          <td className="usage-nowrap">
                            <span className="usage-cell-main">{row.profile || "—"}</span>
                          </td>
                          <td className="usage-nowrap">{row.cardName || row.cardId || "官方 / 未识别"}</td>
                          <td className="mono usage-cell-main" title={row.project ? `项目：${row.project}` : undefined}>
                            {row.model}
                          </td>
                          <td
                            className="num mono usage-nowrap"
                            title={`未命中输入 ${fmtInt(row.inputTokens)} · 缓存读 ${fmtInt(row.cacheReadTokens)} · 缓存写 ${fmtInt(row.cacheCreationTokens)}`}
                          >
                            {fmtTokens(row.inputTokens)}
                          </td>
                          <td className="num mono usage-nowrap">{fmtTokens(row.outputTokens)}</td>
                          <td className="num mono usage-nowrap usage-hit-cell">{fmtHitRate(hitRate)}</td>
                          <td className="num mono usage-nowrap">{fmtUsd(row.costUsd)}</td>
                          <td className="num mono usage-nowrap">{fmtLatency(row.latencyMs)}</td>
                          <td className="num mono usage-nowrap">
                            <span className={bad ? "usage-status bad" : "usage-status ok"}>{row.statusCode}</span>
                          </td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
              </div>

              <div className="usage-pager">
                <span className="usage-panel-note">
                  第 {page + 1} / {totalPages} 页
                </span>
                <div className="usage-pager-btns">
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={page === 0}
                    onClick={() => setPage((p) => Math.max(0, p - 1))}
                  >
                    上一页
                  </button>
                  <button
                    type="button"
                    className="btn btn-sm"
                    disabled={page + 1 >= totalPages}
                    onClick={() => setPage((p) => p + 1)}
                  >
                    下一页
                  </button>
                </div>
              </div>
            </>
          )}
        </motion.section>
      </div>

      {/* 价格表弹窗 */}
      <AnimatePresence>
        {priceModalOpen && (
          <PricingModal
            onClose={() => setPriceModalOpen(false)}
            onChanged={() => void fetchData(filter, page)}
            onToast={onToast}
          />
        )}
      </AnimatePresence>

      {/* 单条请求详情弹窗 */}
      <AnimatePresence>
        {expandedRow && (
          <ModalDialog label="请求详情" onClose={() => setExpandedRow(null)}>
            <div className="modal-card narrow">
              <div className="mc-head flat">
                <div className="mc-top">
                  <h2 className="mc-title">请求详情</h2>
                  <button type="button" className="btn-circle" aria-label="关闭" onClick={() => setExpandedRow(null)}>
                    <CloseIcon />
                  </button>
                </div>
              </div>
              <div className="mc-body usage-detail-body">
                <dl className="usage-kv">
                  <dt>时间</dt>
                  <dd className="mono">{fmtTime(expandedRow.createdAt)}</dd>
                  <dt>来源 / 协议</dt>
                  <dd className="mono">
                    {sourceLabel(expandedRow.source)}
                    {expandedRow.protocol ? ` · ${expandedRow.protocol}` : ""}
                    {expandedRow.isClassifier ? " · auto 分类器" : ""}
                  </dd>
                  <dt>环境</dt>
                  <dd>{expandedRow.profile || "—"}</dd>
                  <dt>模型卡</dt>
                  <dd>{expandedRow.cardName || expandedRow.cardId || "官方 / 未绑定"}</dd>
                  <dt>模型</dt>
                  <dd className="mono">{expandedRow.model}</dd>
                  <dt>项目目录</dt>
                  <dd className="mono">{expandedRow.project || "—"}</dd>
                  <dt>Token 明细</dt>
                  <dd className="mono">
                    输入 {fmtInt(expandedRow.inputTokens)} / 输出 {fmtInt(expandedRow.outputTokens)} / 缓存读{" "}
                    {fmtInt(expandedRow.cacheReadTokens)} / 缓存写 {fmtInt(expandedRow.cacheCreationTokens)}
                  </dd>
                  <dt>缓存命中率</dt>
                  <dd className="mono">
                    {fmtHitRate(
                      computeRowHitRate(
                        expandedRow.inputTokens,
                        expandedRow.cacheReadTokens,
                        expandedRow.cacheCreationTokens,
                      ),
                    )}
                  </dd>
                  <dt>估算费用</dt>
                  <dd className="mono">{fmtUsd(expandedRow.costUsd)}</dd>
                  <dt>状态与耗时</dt>
                  <dd className="mono">
                    HTTP {expandedRow.statusCode} · 总计 {fmtLatency(expandedRow.latencyMs)}
                    {expandedRow.firstTokenMs != null ? ` · 首字 ${fmtLatency(expandedRow.firstTokenMs)}` : ""}
                  </dd>
                  {expandedRow.errorMessage && (
                    <>
                      <dt>错误信息</dt>
                      <dd className="mono usage-err-box">{expandedRow.errorMessage}</dd>
                    </>
                  )}
                </dl>
              </div>
            </div>
          </ModalDialog>
        )}
      </AnimatePresence>
    </div>
  );
}
