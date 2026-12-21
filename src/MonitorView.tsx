import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { save } from "@tauri-apps/plugin-dialog";
import { motion } from "motion/react";
import { createDirectionalVariants, type SlideMotion } from "./motion";
import {
  ChevronDownIcon,
  CopyIcon,
  DownloadIcon,
  PauseIcon,
  PlayIcon,
  SearchIcon,
  TrashIcon,
} from "./icons";
import { SegControl } from "./ui";
import type {
  LiveGatewaySession,
  MonitorPush,
  MonitorSnapshot,
  MonitorTrace,
  UpstreamRound,
} from "./types";

type DetailTab = "overview" | "client_in" | "upstream_out" | "upstream_in" | "client_out";
type StatusFilter = "all" | "active" | "done" | "error";

const PROTO_LABEL: Record<string, string> = {
  anthropic: "Anthropic",
  openai_chat: "OpenAI Chat",
  openai_responses: "Responses",
  gemini_native: "Gemini",
  openai_oauth: "OpenAI 登录",
  openai_siwc: "ChatGPT (SIWC)",
  antigravity: "Antigravity",
  ai_studio: "AI Studio",
  gateway: "网关",
};

const STAGE_LABEL: Record<string, string> = {
  main: "主请求",
  retry_401: "401 重试",
  search_web: "内置搜索",
  search_followup: "搜索续接",
};

const MAX_TRACES_UI = 200;
const ARRAY_PAGE_SIZE = 100;
const LONG_STRING_LIMIT = 160;

function fmtBytes(n: number): string {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / (1024 * 1024)).toFixed(2)} MB`;
}

function fmtChars(n: number): string {
  if (n >= 1000) return `${(n / 1000).toFixed(1)}K 字`;
  return `${n} 字`;
}

function fmtTimeMs(ms: number): string {
  const d = new Date(ms);
  const pad = (x: number, w = 2) => String(x).padStart(w, "0");
  return `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}.${pad(d.getMilliseconds(), 3)}`;
}

function fmtLatency(ms: number | null): string {
  if (ms === null || ms === undefined) return "—";
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`;
  return `${ms}ms`;
}

function fmtTokens(n: number): string {
  if (n >= 1_000_000) return `${(n / 1_000_000).toFixed(2)}M`;
  if (n >= 1_000) return `${(n / 1_000).toFixed(1)}K`;
  return String(n);
}

function shortDir(p: string): string {
  if (!p) return "—";
  const clean = p.replace(/[\\/]+$/, "");
  const parts = clean.split(/[\\/]/);
  return parts[parts.length - 1] || p;
}

function tryParseJson(raw: string): { ok: true; value: unknown } | { ok: false } {
  const trimmed = raw.trim();
  if (!trimmed) return { ok: false };
  const first = trimmed[0];
  if (first !== "{" && first !== "[") return { ok: false };
  try {
    return { ok: true, value: JSON.parse(trimmed) };
  } catch {
    return { ok: false };
  }
}

function clipOneLine(s: string, max = 72): string {
  const flat = s.replace(/\s+/g, " ").trim();
  if (flat.length <= max) return flat;
  return `${flat.slice(0, max)}…`;
}

const HINT_KEYS = ["role", "type", "name", "model", "event", "status", "id"] as const;

function summarizeObjectHint(obj: Record<string, unknown>): string {
  for (const k of HINT_KEYS) {
    const v = obj[k];
    if (typeof v === "string" && v.trim()) {
      return `${k}: "${clipOneLine(v, 36)}"`;
    }
  }
  return "";
}

type SseItem = {
  idx: number;
  event: string;
  data: string;
};

function parseSseFrames(raw: string): SseItem[] {
  if (!raw.trim()) return [];
  const frames = raw.split(/\r?\n\r?\n/);
  const out: SseItem[] = [];
  for (const frame of frames) {
    if (!frame.trim()) continue;
    let event = "";
    const dataLines: string[] = [];
    for (const line of frame.split(/\r?\n/)) {
      if (line.startsWith("event:")) {
        event = line.slice(6).trim();
      } else if (line.startsWith("data:")) {
        dataLines.push(line.slice(5).trimStart());
      }
    }
    if (!event && dataLines.length === 0) continue;
    out.push({
      idx: out.length + 1,
      event: event || "data",
      data: dataLines.join("\n"),
    });
  }
  return out;
}

// ChatGPT 登录时，完成事件中的 service_tier 不能单独证明是否提速。
function reportedCodexTier(raw: string): string | null {
  const json = tryParseJson(raw);
  if (json.ok) {
    const tier = (json.value as { service_tier?: unknown }).service_tier;
    return typeof tier === "string" ? tier : null;
  }
  for (const frame of parseSseFrames(raw).reverse()) {
    if (!frame.data.includes("service_tier")) continue;
    const parsed = tryParseJson(frame.data);
    if (!parsed.ok) continue;
    const event = parsed.value as { type?: string; response?: { service_tier?: unknown } };
    if (["response.completed", "response.done", "response.incomplete"].includes(event.type ?? frame.event)) {
      const tier = event.response?.service_tier;
      return typeof tier === "string" ? tier : null;
    }
  }
  return null;
}

function summarizeSseFrame(parsed: { ok: true; value: unknown } | { ok: false }, rawData: string): string {
  if (!parsed.ok || !parsed.value || typeof parsed.value !== "object" || Array.isArray(parsed.value)) {
    return clipOneLine(rawData, 80);
  }
  const obj = parsed.value as Record<string, unknown>;

  // Anthropic SSE
  const delta = obj.delta as Record<string, unknown> | undefined;
  if (delta && typeof delta === "object") {
    if (typeof delta.text === "string") return `text: ${clipOneLine(delta.text, 64)}`;
    if (typeof delta.thinking === "string") return `thinking: ${clipOneLine(delta.thinking, 64)}`;
    if (typeof delta.partial_json === "string") return `input: ${clipOneLine(delta.partial_json, 64)}`;
    if (typeof delta.stop_reason === "string") return `stop_reason: ${delta.stop_reason}`;
  }
  const cb = obj.content_block as Record<string, unknown> | undefined;
  if (cb && typeof cb === "object") {
    const t = String(cb.type ?? "");
    const name = typeof cb.name === "string" ? ` · ${cb.name}` : "";
    return `${t}${name}`;
  }
  const msg = obj.message as Record<string, unknown> | undefined;
  if (msg && typeof msg === "object" && typeof msg.model === "string") {
    return msg.model;
  }
  const err = obj.error as Record<string, unknown> | undefined;
  if (err && typeof err === "object" && typeof err.message === "string") {
    return clipOneLine(err.message, 72);
  }

  // OpenAI Responses SSE
  if (typeof obj.delta === "string") return clipOneLine(obj.delta, 72);
  const item = obj.item as Record<string, unknown> | undefined;
  if (item && typeof item === "object") {
    const t = String(item.type ?? "");
    const name = typeof item.name === "string" ? ` · ${item.name}` : "";
    return `${t}${name}`;
  }

  // OpenAI Chat SSE
  const choices = obj.choices as Array<Record<string, unknown>> | undefined;
  if (Array.isArray(choices) && choices[0]) {
    const cDelta = choices[0].delta as Record<string, unknown> | undefined;
    if (cDelta && typeof cDelta.content === "string" && cDelta.content) {
      return clipOneLine(cDelta.content, 72);
    }
    if (typeof choices[0].finish_reason === "string") {
      return `finish: ${choices[0].finish_reason}`;
    }
  }

  // Gemini / Antigravity SSE
  const inner = (obj.response as Record<string, unknown> | undefined) ?? obj;
  const cands = inner.candidates as Array<Record<string, unknown>> | undefined;
  if (Array.isArray(cands) && cands[0]) {
    const content = cands[0].content as Record<string, unknown> | undefined;
    const parts = content?.parts as Array<Record<string, unknown>> | undefined;
    if (Array.isArray(parts) && parts[0]) {
      const p0 = parts[0];
      if (p0.functionCall && typeof p0.functionCall === "object") {
        const fc = p0.functionCall as Record<string, unknown>;
        return `call: ${String(fc.name ?? "")}`;
      }
      if (typeof p0.text === "string") {
        return `${p0.thought ? "thought: " : ""}${clipOneLine(p0.text, 64)}`;
      }
    }
    if (typeof cands[0].finishReason === "string") {
      return `finish: ${cands[0].finishReason}`;
    }
  }

  const hint = summarizeObjectHint(obj);
  return hint || `{${Object.keys(obj).length}}`;
}

type PreviewBlock =
  | { kind: "thinking"; text: string }
  | { kind: "text"; text: string }
  | { kind: "tool_use"; name: string; inputRaw: string; inputVal?: unknown }
  | { kind: "server_tool"; name: string; detailVal?: unknown; detailRaw: string }
  | { kind: "error"; text: string };

/** 从 Anthropic SSE 或 JSON 响应体中重建可视化内容块（流式过程中也能实时增量展示）。 */
function parseAnthropicResponsePreview(raw: string): PreviewBlock[] {
  const trimmed = raw.trim();
  if (!trimmed) return [];

  if (trimmed.startsWith("{")) {
    const parsed = tryParseJson(trimmed);
    if (!parsed.ok || !parsed.value || typeof parsed.value !== "object") return [];
    const obj = parsed.value as Record<string, unknown>;
    if (obj.type === "error") {
      const err = (obj.error ?? {}) as Record<string, unknown>;
      if (err.message) {
        return [{ kind: "error", text: `${String(err.type ?? "error")}: ${String(err.message)}` }];
      }
    }
    if (Array.isArray(obj.content)) {
      const blocks: PreviewBlock[] = [];
      for (const c of obj.content) {
        if (!c || typeof c !== "object") continue;
        const item = c as Record<string, unknown>;
        if (item.type === "thinking" && typeof item.thinking === "string") {
          blocks.push({ kind: "thinking", text: item.thinking });
        } else if (item.type === "text" && typeof item.text === "string") {
          blocks.push({ kind: "text", text: item.text });
        } else if (item.type === "tool_use") {
          const val = item.input ?? {};
          blocks.push({
            kind: "tool_use",
            name: String(item.name ?? ""),
            inputRaw: JSON.stringify(val, null, 2),
            inputVal: val,
          });
        } else if (item.type === "server_tool_use" || item.type === "web_search_tool_result") {
          const val = item.input ?? item.content ?? {};
          blocks.push({
            kind: "server_tool",
            name: String(item.name ?? item.type),
            detailVal: val,
            detailRaw: JSON.stringify(val, null, 2),
          });
        }
      }
      return blocks;
    }
    return [];
  }

  const frames = parseSseFrames(raw);
  if (frames.length === 0) return [];
  const byIndex = new Map<number, PreviewBlock>();
  const extras: PreviewBlock[] = [];

  for (const f of frames) {
    if (!f.data || f.data === "[DONE]") continue;
    const parsed = tryParseJson(f.data);
    if (!parsed.ok || !parsed.value || typeof parsed.value !== "object") continue;
    const obj = parsed.value as Record<string, unknown>;
    const ty = String(obj.type ?? f.event);
    if (ty === "content_block_start") {
      const idx = Number(obj.index ?? byIndex.size);
      const cb = (obj.content_block ?? {}) as Record<string, unknown>;
      const cbType = String(cb.type ?? "");
      if (cbType === "thinking") {
        byIndex.set(idx, { kind: "thinking", text: String(cb.thinking ?? "") });
      } else if (cbType === "text") {
        byIndex.set(idx, { kind: "text", text: String(cb.text ?? "") });
      } else if (cbType === "tool_use") {
        const hasInit = cb.input && typeof cb.input === "object" && Object.keys(cb.input as object).length > 0;
        byIndex.set(idx, {
          kind: "tool_use",
          name: String(cb.name ?? ""),
          inputRaw: hasInit ? JSON.stringify(cb.input, null, 2) : "",
          inputVal: hasInit ? cb.input : undefined,
        });
      } else if (cbType === "server_tool_use" || cbType === "web_search_tool_result") {
        const val = cb.input ?? cb.content ?? {};
        byIndex.set(idx, {
          kind: "server_tool",
          name: String(cb.name ?? cbType),
          detailVal: val,
          detailRaw: JSON.stringify(val, null, 2),
        });
      }
    } else if (ty === "content_block_delta") {
      const idx = Number(obj.index ?? 0);
      const delta = (obj.delta ?? {}) as Record<string, unknown>;
      const dType = String(delta.type ?? "");
      const cur = byIndex.get(idx);
      if (dType === "thinking_delta" && typeof delta.thinking === "string") {
        if (cur && cur.kind === "thinking") cur.text += delta.thinking;
        else byIndex.set(idx, { kind: "thinking", text: delta.thinking });
      } else if (dType === "text_delta" && typeof delta.text === "string") {
        if (cur && cur.kind === "text") cur.text += delta.text;
        else byIndex.set(idx, { kind: "text", text: delta.text });
      } else if (dType === "input_json_delta" && typeof delta.partial_json === "string") {
        if (cur && cur.kind === "tool_use") {
          cur.inputRaw += delta.partial_json;
          cur.inputVal = undefined;
        }
      }
    } else if (ty === "error") {
      const err = (obj.error ?? {}) as Record<string, unknown>;
      extras.push({
        kind: "error",
        text: `${String(err.type ?? "error")}: ${String(err.message ?? f.data)}`,
      });
    }
  }

  const ordered = Array.from(byIndex.entries())
    .sort((a, b) => a[0] - b[0])
    .map(([, block]) => {
      if (block.kind === "tool_use" && block.inputVal === undefined && block.inputRaw.trim()) {
        const p = tryParseJson(block.inputRaw);
        if (p.ok) return { ...block, inputVal: p.value };
      }
      return block;
    });
  return [...ordered, ...extras];
}

type RequestSummary = {
  systemText: string;
  messageCount: number;
  lastMessages: { role: string; text: string }[];
  toolCount: number;
  effort?: string;
};

function extractContentSummary(content: unknown): string {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  const parts: string[] = [];
  for (const item of content) {
    if (!item || typeof item !== "object") continue;
    const obj = item as Record<string, unknown>;
    const t = String(obj.type ?? "");
    if (t === "text" && typeof obj.text === "string") {
      parts.push(obj.text);
    } else if (t === "tool_use") {
      parts.push(`[tool_use: ${String(obj.name ?? "")}]`);
    } else if (t === "tool_result") {
      const inner = typeof obj.content === "string" ? obj.content : extractContentSummary(obj.content);
      parts.push(`[tool_result${obj.is_error ? " (error)" : ""}] ${inner}`);
    } else if (t === "image") {
      parts.push("[image]");
    } else if (t === "thinking") {
      parts.push("[thinking]");
    }
  }
  return parts.join("\n").trim();
}

function parseAnthropicRequestSummary(raw: string): RequestSummary | null {
  const parsed = tryParseJson(raw);
  if (!parsed.ok || !parsed.value || typeof parsed.value !== "object" || Array.isArray(parsed.value)) {
    return null;
  }
  const obj = parsed.value as Record<string, unknown>;
  let systemText = "";
  if (typeof obj.system === "string") {
    systemText = obj.system;
  } else if (Array.isArray(obj.system)) {
    systemText = obj.system
      .map((s) =>
        s && typeof s === "object" && typeof (s as Record<string, unknown>).text === "string"
          ? (s as Record<string, unknown>).text
          : "",
      )
      .filter(Boolean)
      .join("\n\n");
  }
  const msgs = Array.isArray(obj.messages) ? obj.messages : [];
  if (msgs.length === 0 && !systemText) return null;
  const lastMessages = msgs.slice(-3).map((m) => {
    const mo = (m ?? {}) as Record<string, unknown>;
    return {
      role: String(mo.role ?? "user"),
      text: extractContentSummary(mo.content),
    };
  });
  const tools = Array.isArray(obj.tools) ? obj.tools : [];
  const outputCfg = obj.output_config as Record<string, unknown> | undefined;
  const effort = typeof outputCfg?.effort === "string" ? outputCfg.effort : undefined;
  return {
    systemText,
    messageCount: msgs.length,
    lastMessages,
    toolCount: tools.length,
    effort,
  };
}

function mergeTraces(prev: MonitorTrace[], incoming: MonitorTrace[]): MonitorTrace[] {
  const byId = new Map<string, MonitorTrace>();
  for (const t of prev) byId.set(t.traceId, t);
  for (const t of incoming) byId.set(t.traceId, t);
  const merged = Array.from(byId.values());
  merged.sort((a, b) => b.startedAt - a.startedAt);
  return merged.slice(0, MAX_TRACES_UI);
}

type ExpandSignal = {
  seq: number;
  maxDepth: number;
};

function JsonNode({
  name,
  value,
  depth,
  expandSig,
  onCopy,
}: {
  name?: string | number;
  value: unknown;
  depth: number;
  expandSig: ExpandSignal;
  onCopy: (text: string, label: string) => void;
}) {
  const isArr = Array.isArray(value);
  const isObj = value !== null && typeof value === "object" && !isArr;
  const isContainer = isArr || isObj;

  const entries = useMemo<[string | number, unknown][]>(() => {
    if (isArr) return (value as unknown[]).map((v, i) => [i, v]);
    if (isObj) return Object.entries(value as Record<string, unknown>);
    return [];
  }, [isArr, isObj, value]);

  const isEmptyContainer = isContainer && entries.length === 0;

  const [open, setOpen] = useState(() => depth < expandSig.maxDepth);
  const [strOpen, setStrOpen] = useState(false);
  const [visibleCount, setVisibleCount] = useState(ARRAY_PAGE_SIZE);

  useEffect(() => {
    setOpen(depth < expandSig.maxDepth);
  }, [expandSig.seq, expandSig.maxDepth, depth]);

  const handleCopy = (e: React.MouseEvent) => {
    e.stopPropagation();
    const text = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    onCopy(text, name !== undefined ? String(name) : "JSON");
  };

  const renderKey = () =>
    name !== undefined ? (
      <>
        <span className={typeof name === "number" ? "mon-jn-idx" : "mon-jn-key"}>
          {typeof name === "number" ? `[${name}]` : name}
        </span>
        <span className="mon-jn-colon">:</span>
      </>
    ) : null;

  if (!isContainer || isEmptyContainer) {
    let valNode: React.ReactNode;
    if (isEmptyContainer) {
      valNode = <span className="mon-jn-punct">{isArr ? "[]" : "{}"}</span>;
    } else if (value === null) {
      valNode = <span className="mon-jn-null">null</span>;
    } else if (typeof value === "boolean") {
      valNode = <span className="mon-jn-bool">{String(value)}</span>;
    } else if (typeof value === "number") {
      valNode = <span className="mon-jn-num">{String(value)}</span>;
    } else if (typeof value === "string") {
      const isLong = value.length > LONG_STRING_LIMIT || value.includes("\n");
      if (!isLong) {
        valNode = <span className="mon-jn-str">"{value}"</span>;
      } else {
        valNode = (
          <span className="mon-jn-str-wrap">
            <button
              type="button"
              className="mon-jn-str-toggle"
              onClick={() => setStrOpen((v) => !v)}
            >
              <span className="mon-jn-str">"{clipOneLine(value, 120)}"</span>
              <span className="mon-jn-badge">{fmtChars(value.length)}</span>
            </button>
          </span>
        );
      }
    } else {
      valNode = <span className="mon-jn-null">{String(value)}</span>;
    }

    return (
      <div className="mon-jn-item">
        <div className="mon-jn-row">
          <span className="mon-jn-spacer" />
          {renderKey()}
          {valNode}
          <button
            type="button"
            className="mon-jn-copy"
            title="复制"
            onClick={handleCopy}
          >
            <CopyIcon className="ui-icon" />
          </button>
        </div>
        {typeof value === "string" && strOpen && (
          <pre className="mon-jn-long">{value}</pre>
        )}
      </div>
    );
  }

  const hint = !open && isObj ? summarizeObjectHint(value as Record<string, unknown>) : "";
  const shownEntries = isArr && entries.length > visibleCount ? entries.slice(0, visibleCount) : entries;
  const remaining = entries.length - shownEntries.length;

  return (
    <div className="mon-jn-item">
      <div
        className="mon-jn-row mon-jn-branch"
        role="button"
        tabIndex={0}
        onClick={() => setOpen((o) => !o)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen((o) => !o);
          }
        }}
      >
        <ChevronDownIcon className={`mon-jn-chev ${open ? "open" : ""}`} />
        {renderKey()}
        <span className="mon-jn-punct">
          {open ? (isArr ? "[" : "{") : isArr ? `[${entries.length}]` : `{${entries.length}}`}
        </span>
        {!open && hint && <span className="mon-jn-hint">{hint}</span>}
        <button
          type="button"
          className="mon-jn-copy"
          title="复制"
          onClick={handleCopy}
        >
          <CopyIcon className="ui-icon" />
        </button>
      </div>
      {open && (
        <div className="mon-jn-children">
          {shownEntries.map(([k, v]) => (
            <JsonNode
              key={String(k)}
              name={k}
              value={v}
              depth={depth + 1}
              expandSig={expandSig}
              onCopy={onCopy}
            />
          ))}
          {remaining > 0 && (
            <button
              type="button"
              className="mon-jn-more"
              onClick={() => setVisibleCount((c) => c + ARRAY_PAGE_SIZE)}
            >
              显示更多（剩余 {remaining} 项）
            </button>
          )}
        </div>
      )}
    </div>
  );
}

function SseFrameRow({
  frame,
  forceOpenSig,
  onCopy,
}: {
  frame: SseItem;
  forceOpenSig: { seq: number; open: boolean };
  onCopy: (text: string, label: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const parsed = useMemo(() => tryParseJson(frame.data), [frame.data]);
  const summary = useMemo(() => summarizeSseFrame(parsed, frame.data), [parsed, frame.data]);
  const innerSig = useMemo<ExpandSignal>(() => ({ seq: 0, maxDepth: 2 }), []);

  useEffect(() => {
    if (forceOpenSig.seq > 0) setOpen(forceOpenSig.open);
  }, [forceOpenSig.seq, forceOpenSig.open]);

  return (
    <div className={`mon-sse-frame ${open ? "open" : ""}`}>
      <div
        className="mon-sse-head"
        role="button"
        tabIndex={0}
        onClick={() => setOpen((o) => !o)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen((o) => !o);
          }
        }}
      >
        <ChevronDownIcon className={`mon-jn-chev ${open ? "open" : ""}`} />
        <span className="mon-sse-idx mono">#{frame.idx}</span>
        <span className="mon-sse-ev mono">{frame.event}</span>
        {!open && <span className="mon-sse-summary mono">{summary}</span>}
        <button
          type="button"
          className="mon-jn-copy"
          title="复制本帧"
          onClick={(e) => {
            e.stopPropagation();
            onCopy(frame.data, `帧 #${frame.idx}`);
          }}
        >
          <CopyIcon className="ui-icon" />
        </button>
      </div>
      {open && (
        <div className="mon-sse-body">
          {parsed.ok ? (
            <div className="mon-jtree mon-jtree-embedded">
              <JsonNode value={parsed.value} depth={0} expandSig={innerSig} onCopy={onCopy} />
            </div>
          ) : (
            <pre className="mon-code mon-code-compact">{frame.data}</pre>
          )}
        </div>
      )}
    </div>
  );
}

function HeadersDisclosure({
  title,
  headers,
  defaultOpen = false,
}: {
  title: string;
  headers: [string, string][];
  defaultOpen?: boolean;
}) {
  const [open, setOpen] = useState(defaultOpen);
  if (headers.length === 0) return null;
  return (
    <div className="mon-disclosure">
      <button type="button" className="mon-disclosure-hd" onClick={() => setOpen((o) => !o)}>
        <ChevronDownIcon className={`mon-chev ${open ? "open" : ""}`} />
        <span>{title}</span>
        <span className="mon-count-tag">{headers.length}</span>
      </button>
      {open && (
        <div className="mon-headers-grid">
          {headers.map(([k, v], i) => (
            <div key={`${k}-${i}`} className="mon-header-row">
              <span className="mon-header-k mono">{k}</span>
              <span className="mon-header-v mono">{v}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

function PayloadViewer({
  raw,
  bytes,
  truncated,
  isSseHint,
  emptyText,
  onCopy,
}: {
  raw: string;
  bytes: number;
  truncated: boolean;
  isSseHint: boolean;
  emptyText: string;
  onCopy: (text: string, label: string) => void;
}) {
  const sseFrames = useMemo(() => (isSseHint ? parseSseFrames(raw) : []), [raw, isSseHint]);
  const hasSse = isSseHint && sseFrames.length > 0;
  const parsedJson = useMemo(() => (hasSse ? ({ ok: false } as const) : tryParseJson(raw)), [raw, hasSse]);
  const hasTree = parsedJson.ok;

  const [mode, setMode] = useState<"structured" | "raw">("structured");
  const [expandSig, setExpandSig] = useState<ExpandSignal>({ seq: 0, maxDepth: 1 });
  const [sseOpenSig, setSseOpenSig] = useState<{ seq: number; open: boolean }>({ seq: 0, open: false });

  if (!raw && bytes === 0) {
    return <div className="mon-empty-pane">{emptyText}</div>;
  }

  const canStructure = hasSse || hasTree;

  return (
    <div className="mon-payload">
      <div className="mon-payload-bar">
        <div className="mon-payload-meta">
          <span className="mono">{fmtBytes(bytes)}</span>
          {hasSse && <span>· {sseFrames.length} 帧</span>}
          {truncated && <span className="mon-trunc-badge">已截断</span>}
        </div>
        <div className="mon-payload-actions">
          {canStructure && mode === "structured" && (
            <div className="mon-mini-seg">
              <button
                type="button"
                onClick={() => {
                  if (hasSse) {
                    setSseOpenSig((s) => ({ seq: s.seq + 1, open: true }));
                  } else {
                    setExpandSig((s) => ({ seq: s.seq + 1, maxDepth: 3 }));
                  }
                }}
              >
                展开
              </button>
              <button
                type="button"
                onClick={() => {
                  if (hasSse) {
                    setSseOpenSig((s) => ({ seq: s.seq + 1, open: false }));
                  } else {
                    setExpandSig((s) => ({ seq: s.seq + 1, maxDepth: 1 }));
                  }
                }}
              >
                折叠
              </button>
            </div>
          )}
          {canStructure && (
            <div className="mon-mini-seg">
              <button
                type="button"
                className={mode === "structured" ? "on" : ""}
                onClick={() => setMode("structured")}
              >
                {hasSse ? "事件流" : "树状"}
              </button>
              <button
                type="button"
                className={mode === "raw" ? "on" : ""}
                onClick={() => setMode("raw")}
              >
                原始
              </button>
            </div>
          )}
          <button type="button" className="btn btn-sm" onClick={() => onCopy(raw, "报文")}>
            <CopyIcon className="ui-icon" />
            <span>复制</span>
          </button>
        </div>
      </div>

      {hasSse && mode === "structured" ? (
        <div className="mon-sse-list">
          {sseFrames.map((f) => (
            <SseFrameRow key={f.idx} frame={f} forceOpenSig={sseOpenSig} onCopy={onCopy} />
          ))}
        </div>
      ) : hasTree && mode === "structured" ? (
        <div className="mon-jtree">
          <JsonNode value={parsedJson.value} depth={0} expandSig={expandSig} onCopy={onCopy} />
        </div>
      ) : (
        <pre className="mon-code">{raw}</pre>
      )}
    </div>
  );
}

function PreviewThinking({
  text,
  onCopy,
}: {
  text: string;
  onCopy: (text: string, label: string) => void;
}) {
  const [open, setOpen] = useState(false);

  return (
    <div className="mon-pv-fold">
      <div
        className="mon-pv-fold-hd"
        role="button"
        tabIndex={0}
        onClick={() => setOpen((o) => !o)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen((o) => !o);
          }
        }}
      >
        <ChevronDownIcon className={`mon-jn-chev ${open ? "open" : ""}`} />
        <span className="mon-pv-fold-title">思考</span>
        <span className="mon-pv-fold-meta mono">{fmtChars(text.length)}</span>
        <button
          type="button"
          className="mon-jn-copy"
          title="复制思考"
          onClick={(e) => {
            e.stopPropagation();
            onCopy(text, "思考内容");
          }}
        >
          <CopyIcon className="ui-icon" />
        </button>
      </div>
      {open && <pre className="mon-pv-pre mon-pv-thinking-body">{text}</pre>}
    </div>
  );
}

function PreviewTool({
  name,
  badge,
  val,
  raw,
  onCopy,
}: {
  name: string;
  badge?: string;
  val?: unknown;
  raw: string;
  onCopy: (text: string, label: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const sig = useMemo<ExpandSignal>(() => ({ seq: 0, maxDepth: 1 }), []);

  return (
    <div className="mon-pv-fold">
      <div
        className="mon-pv-fold-hd"
        role="button"
        tabIndex={0}
        onClick={() => setOpen((o) => !o)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen((o) => !o);
          }
        }}
      >
        <ChevronDownIcon className={`mon-jn-chev ${open ? "open" : ""}`} />
        {badge && <span className="mon-pv-fold-meta">{badge}</span>}
        <span className="mon-pv-tool-name mono">{name}</span>
        <button
          type="button"
          className="mon-jn-copy"
          title="复制参数"
          onClick={(e) => {
            e.stopPropagation();
            onCopy(raw || "{}", name);
          }}
        >
          <CopyIcon className="ui-icon" />
        </button>
      </div>
      {open && (
        <div className="mon-pv-fold-body">
          {val !== undefined ? (
            <div className="mon-jtree mon-jtree-embedded">
              <JsonNode value={val} depth={0} expandSig={sig} onCopy={onCopy} />
            </div>
          ) : (
            <pre className="mon-code mon-code-compact">{raw || "{}"}</pre>
          )}
        </div>
      )}
    </div>
  );
}

function PreviewMsgRow({
  role,
  text,
  onCopy,
}: {
  role: string;
  text: string;
  onCopy: (text: string, label: string) => void;
}) {
  const [open, setOpen] = useState(false);
  const preview = clipOneLine(text, 88);

  return (
    <div className="mon-pv-fold">
      <div
        className="mon-pv-fold-hd"
        role="button"
        tabIndex={0}
        onClick={() => setOpen((o) => !o)}
        onKeyDown={(e) => {
          if (e.key === "Enter" || e.key === " ") {
            e.preventDefault();
            setOpen((o) => !o);
          }
        }}
      >
        <ChevronDownIcon className={`mon-jn-chev ${open ? "open" : ""}`} />
        <span className={`mon-pv-role ${role}`}>{role}</span>
        {!open && <span className="mon-sse-summary">{preview || "—"}</span>}
        <span className="mon-pv-fold-meta mono">{fmtChars(text.length)}</span>
        <button
          type="button"
          className="mon-jn-copy"
          title="复制消息"
          onClick={(e) => {
            e.stopPropagation();
            onCopy(text, "消息内容");
          }}
        >
          <CopyIcon className="ui-icon" />
        </button>
      </div>
      {open && <pre className="mon-pv-pre mon-pv-thinking-body">{text || "—"}</pre>}
    </div>
  );
}

function OverviewPane({
  trace,
  onJump,
  onCopy,
}: {
  trace: MonitorTrace;
  onJump: (tab: DetailTab) => void;
  onCopy: (text: string, label: string) => void;
}) {
  const [showSystem, setShowSystem] = useState(false);
  const [showAllMsgs, setShowAllMsgs] = useState(false);

  const reqSummary = useMemo(() => parseAnthropicRequestSummary(trace.clientBody), [trace.clientBody]);
  const respBlocks = useMemo(
    () => parseAnthropicResponsePreview(trace.clientResponseBody),
    [trace.clientResponseBody],
  );

  const upstreamReqBytes = useMemo(
    () => trace.upstreamRounds.reduce((a, r) => a + r.requestBodyBytes, 0),
    [trace.upstreamRounds],
  );
  const upstreamRespBytes = useMemo(
    () => trace.upstreamRounds.reduce((a, r) => a + r.responseBodyBytes, 0),
    [trace.upstreamRounds],
  );
  const lastRound = trace.upstreamRounds[trace.upstreamRounds.length - 1];
  const lastUpstreamStatus = lastRound?.responseStatus ?? null;
  const isLive = trace.status === "pending" || trace.status === "streaming";
  const fastRequested = trace.protocol === "openai_oauth" && lastRound?.requestHeaders.some(
    ([name, value]) => name.toLowerCase() === "x-codex-routing-hint" && value.endsWith(";tier=priority"),
  );
  const reportedTier = useMemo(
    () => fastRequested && !isLive ? reportedCodexTier(lastRound.responseBody) : null,
    [fastRequested, isLive, lastRound?.responseBody],
  );
  const shownMsgs = reqSummary
    ? showAllMsgs
      ? reqSummary.lastMessages
      : reqSummary.lastMessages.slice(-1)
    : [];

  return (
    <div className="mon-overview">
      {/* 单行链路条：四方向对应四个标签页，点击直达 */}
      <div className="mon-flow-bar">
        <button type="button" className="mon-flow-step" onClick={() => onJump("client_in")}>
          <span className="mon-flow-dir">入站</span>
          <span className="mon-flow-bytes mono">{fmtBytes(trace.clientBodyBytes)}</span>
        </button>
        <span className="mon-flow-sep">→</span>
        <button type="button" className="mon-flow-step" onClick={() => onJump("upstream_out")}>
          <span className="mon-flow-dir">上游</span>
          <span className="mon-flow-bytes mono">
            {trace.upstreamRounds.length > 0 ? fmtBytes(upstreamReqBytes) : "—"}
          </span>
          {trace.upstreamRounds.length > 1 && (
            <span className="mon-flow-tag">{trace.upstreamRounds.length} 轮</span>
          )}
        </button>
        <span className="mon-flow-sep">→</span>
        <button type="button" className="mon-flow-step" onClick={() => onJump("upstream_in")}>
          <span className="mon-flow-dir">返回</span>
          <span className="mon-flow-bytes mono">
            {trace.upstreamRounds.length > 0 ? fmtBytes(upstreamRespBytes) : "—"}
          </span>
          {lastUpstreamStatus !== null && (
            <span className={`mon-flow-code mono ${lastUpstreamStatus >= 400 ? "bad" : ""}`}>
              {lastUpstreamStatus}
            </span>
          )}
        </button>
        <span className="mon-flow-sep">→</span>
        <button type="button" className="mon-flow-step" onClick={() => onJump("client_out")}>
          <span className="mon-flow-dir">出站</span>
          <span className="mon-flow-bytes mono">{fmtBytes(trace.clientResponseBodyBytes)}</span>
          {trace.clientResponseStatus !== null && (
            <span className={`mon-flow-code mono ${trace.clientResponseStatus >= 400 ? "bad" : ""}`}>
              {trace.clientResponseStatus}
            </span>
          )}
        </button>
      </div>

      {fastRequested && (
        <div className="set-sub" title="ChatGPT 登录时，单凭返回的 service_tier 无法确认实际提速幅度。">
          已请求 Codex Fast · {isLive ? "等待上游返回" : `上游返回的 service_tier 为 ${reportedTier ?? "未知"}`}
        </div>
      )}

      {/* 响应主体（置顶） */}
      <div className="mon-pv-section">
        {respBlocks.length === 0 ? (
          <div className="mon-pv-empty">{isLive ? "等待响应…" : "无预览内容"}</div>
        ) : (
          <div className="mon-pv-stream">
            {respBlocks.map((blk, i) => {
              if (blk.kind === "thinking") {
                return (
                  <PreviewThinking
                    key={`t-${i}`}
                    text={blk.text}
                    onCopy={onCopy}
                  />
                );
              }
              if (blk.kind === "text") {
                return (
                  <div key={`x-${i}`} className="mon-pv-text">
                    <pre className="mon-pv-pre">{blk.text}</pre>
                    <button
                      type="button"
                      className="mon-jn-copy mon-pv-text-copy"
                      title="复制文本"
                      onClick={() => onCopy(blk.text, "响应文本")}
                    >
                      <CopyIcon className="ui-icon" />
                    </button>
                  </div>
                );
              }
              if (blk.kind === "tool_use") {
                return (
                  <PreviewTool
                    key={`u-${i}`}
                    name={blk.name}
                    val={blk.inputVal}
                    raw={blk.inputRaw}
                    onCopy={onCopy}
                  />
                );
              }
              if (blk.kind === "server_tool") {
                return (
                  <PreviewTool
                    key={`s-${i}`}
                    name={blk.name}
                    badge="搜索"
                    val={blk.detailVal}
                    raw={blk.detailRaw}
                    onCopy={onCopy}
                  />
                );
              }
              return (
                <div key={`e-${i}`} className="mon-error-banner">
                  {blk.text}
                </div>
              );
            })}
          </div>
        )}
      </div>

      {/* 入站上下文（紧凑置于下方） */}
      {reqSummary && (
        <div className="mon-pv-ctx">
          <div className="mon-pv-ctx-hd">
            <span className="mon-pv-ctx-title">入站</span>
            <span className="mon-pv-ctx-meta mono">
              {reqSummary.messageCount} 消息
              {reqSummary.systemText ? ` · system ${fmtChars(reqSummary.systemText.length)}` : ""}
              {reqSummary.toolCount > 0 ? ` · ${reqSummary.toolCount} 工具` : ""}
              {reqSummary.effort ? ` · ${reqSummary.effort}` : ""}
            </span>
            <div className="mon-pv-ctx-actions">
              {reqSummary.systemText && (
                <button
                  type="button"
                  className={`mon-pv-chip ${showSystem ? "on" : ""}`}
                  onClick={() => setShowSystem((v) => !v)}
                >
                  system
                </button>
              )}
              {reqSummary.lastMessages.length > 1 && (
                <button
                  type="button"
                  className={`mon-pv-chip ${showAllMsgs ? "on" : ""}`}
                  onClick={() => setShowAllMsgs((v) => !v)}
                >
                  {showAllMsgs ? "仅末条" : `最近 ${reqSummary.lastMessages.length} 条`}
                </button>
              )}
            </div>
          </div>

          {showSystem && reqSummary.systemText && (
            <pre className="mon-pv-system">{reqSummary.systemText}</pre>
          )}

          <div className="mon-pv-msgs">
            {shownMsgs.map((m, i) => (
              <PreviewMsgRow key={i} role={m.role} text={m.text} onCopy={onCopy} />
            ))}
          </div>
        </div>
      )}
    </div>
  );
}

export default function MonitorView({
  getViewMotion,
  onToast,
}: {
  getViewMotion: () => SlideMotion;
  onToast: (msg: string, bad?: boolean) => void;
}) {
  const [enabled, setEnabled] = useState(false);
  const [toggling, setToggling] = useState(false);
  const [sessions, setSessions] = useState<LiveGatewaySession[]>([]);
  const [traces, setTraces] = useState<MonitorTrace[]>([]);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [detailTab, setDetailTab] = useState<DetailTab>("overview");
  const [roundIdx, setRoundIdx] = useState(0);

  // 筛选条件
  const [gatewayFilter, setGatewayFilter] = useState<string>("");
  const [statusFilter, setStatusFilter] = useState<StatusFilter>("all");
  const [search, setSearch] = useState("");
  const [hideClassifier, setHideClassifier] = useState(false);
  const [autoFollow, setAutoFollow] = useState(false);

  const prevTopTraceIdRef = useRef<string | null>(null);

  const viewMotion = useMemo(() => createDirectionalVariants(getViewMotion), [getViewMotion]);

  const applySnapshot = useCallback((snap: MonitorSnapshot) => {
    setEnabled(snap.enabled);
    setSessions(snap.sessions);
    setTraces((prev) => mergeTraces(prev, snap.traces));
  }, []);

  // 挂载时先注册实时推送监听再拉取快照，避免漏掉中间事件或用旧快照覆盖新推送
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | null = null;

    void (async () => {
      try {
        const fn = await listen<MonitorPush>("monitor:update", (ev) => {
          if (cancelled) return;
          const p = ev.payload;
          if (p.kind === "sessions") {
            setSessions(p.sessions);
          } else if (p.kind === "cleared") {
            setTraces([]);
            setSelectedId(null);
          } else if (p.kind === "traces") {
            setTraces((prev) => mergeTraces(prev, p.traces));
          }
        });
        if (cancelled) {
          fn();
          return;
        }
        unlisten = fn;
      } catch (e) {
        if (!cancelled) onToast(String(e), true);
      }

      try {
        const snap = await invoke<MonitorSnapshot>("get_monitor_snapshot");
        if (!cancelled) applySnapshot(snap);
      } catch (e) {
        if (!cancelled) onToast(String(e), true);
      }
    })();

    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [applySnapshot, onToast]);

  // 独立处理默认选中与「跟随最新」，不在 setTraces updater 内嵌套 setState
  useEffect(() => {
    const topId = traces[0]?.traceId ?? null;
    const prevTopId = prevTopTraceIdRef.current;
    prevTopTraceIdRef.current = topId;

    if (!topId) {
      setSelectedId(null);
      return;
    }
    if (autoFollow && topId !== prevTopId) {
      setSelectedId(topId);
      return;
    }
    setSelectedId((cur) => {
      if (cur && traces.some((t) => t.traceId === cur)) return cur;
      return topId;
    });
  }, [traces, autoFollow]);

  // 选中的活跃网关已退出且缓冲中也没有该会话记录时，自动清除筛选避免界面卡死
  useEffect(() => {
    if (!gatewayFilter) return;
    const inSessions = sessions.some((s) => s.id === gatewayFilter);
    if (!inSessions && !traces.some((t) => t.gatewayId === gatewayFilter)) {
      setGatewayFilter("");
    }
  }, [gatewayFilter, sessions, traces]);

  // 未开启监控时，每隔 3 秒静默刷新一次活跃网关列表，方便发现刚启动的终端会话
  useEffect(() => {
    if (enabled) return;
    const timer = window.setInterval(() => {
      if (document.hidden) return;
      void invoke<LiveGatewaySession[]>("refresh_monitor_sessions")
        .then((list) => setSessions(list))
        .catch(() => {});
    }, 3000);
    return () => window.clearInterval(timer);
  }, [enabled]);

  const toggleMonitor = async () => {
    if (toggling) return;
    setToggling(true);
    try {
      const snap = await invoke<MonitorSnapshot>("set_monitor_enabled", { enabled: !enabled });
      applySnapshot(snap);
      onToast(snap.enabled ? "已开启网关实时监控" : "已暂停网关实时监控");
    } catch (e) {
      onToast(String(e), true);
    } finally {
      setToggling(false);
    }
  };

  const clearAll = async () => {
    try {
      await invoke("clear_monitor_traces");
      setTraces([]);
      setSelectedId(null);
      onToast("已清空监控缓冲");
    } catch (e) {
      onToast(String(e), true);
    }
  };

  const filtered = useMemo(() => {
    const q = search.trim().toLowerCase();
    return traces.filter((t) => {
      if (gatewayFilter && t.gatewayId !== gatewayFilter) return false;
      if (hideClassifier && t.isClassifier) return false;
      if (statusFilter === "active" && t.status !== "pending" && t.status !== "streaming") return false;
      if (statusFilter === "done" && t.status !== "done") return false;
      if (statusFilter === "error" && t.status !== "error") return false;
      if (q) {
        const hay = `${t.profile} ${t.cardName} ${t.cardId} ${t.requestedModel} ${t.upstreamModel} ${t.protocol} ${t.path} ${t.clientResponseStatus ?? ""} ${t.error ?? ""}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }, [traces, gatewayFilter, hideClassifier, statusFilter, search]);

  const selected = useMemo(() => {
    if (!selectedId) return filtered[0] ?? null;
    return filtered.find((t) => t.traceId === selectedId) ?? filtered[0] ?? null;
  }, [filtered, selectedId]);

  // 切换选中请求时重置轮次索引
  useEffect(() => {
    setRoundIdx(0);
  }, [selected?.traceId]);

  const activeRound: UpstreamRound | null = useMemo(() => {
    if (!selected || selected.upstreamRounds.length === 0) return null;
    const idx = Math.min(roundIdx, selected.upstreamRounds.length - 1);
    return selected.upstreamRounds[idx] ?? null;
  }, [selected, roundIdx]);

  const copyText = useCallback(
    async (text: string, label: string) => {
      try {
        await navigator.clipboard.writeText(text);
        onToast(`已复制${label}`);
      } catch (e) {
        onToast(`复制失败：${e}`, true);
      }
    },
    [onToast],
  );

  const exportJson = async () => {
    if (filtered.length === 0) {
      onToast("当前没有可导出的监控记录", true);
      return;
    }
    const now = new Date();
    const pad = (x: number) => String(x).padStart(2, "0");
    const defaultName = `clade-gateway-monitor-${now.getFullYear()}${pad(now.getMonth() + 1)}${pad(now.getDate())}-${pad(now.getHours())}${pad(now.getMinutes())}${pad(now.getSeconds())}.json`;
    const path = await save({
      title: "导出网关监控报文（JSON）",
      defaultPath: defaultName,
      filters: [{ name: "JSON", extensions: ["json"] }],
    });
    if (!path) return;
    try {
      const count = await invoke<number>("export_monitor_json", {
        path,
        traceIds: filtered.map((t) => t.traceId),
      });
      onToast(`已导出 ${count} 条请求记录`);
    } catch (e) {
      onToast(String(e), true);
    }
  };

  return (
    <div className="monitor-shell">
      <div className="monitor-inner">
        {/* TOP HEADER */}
        <motion.div className="mon-head" variants={viewMotion.indexed} custom={0}>
          <div className="mon-head-left">
            <h1 className="mon-title serif">网关监控</h1>
          </div>
          <div className="mon-head-actions">
            <button
              type="button"
              className={`btn btn-sm ${enabled ? "" : "btn-primary"}`}
              disabled={toggling}
              onClick={() => void toggleMonitor()}
            >
              {enabled ? <PauseIcon className="ui-icon" /> : <PlayIcon className="ui-icon" />}
              <span>{enabled ? "暂停监控" : "开始监控"}</span>
            </button>
            <button type="button" className="btn btn-sm" onClick={() => void exportJson()}>
              <DownloadIcon className="ui-icon" />
              <span>导出</span>
            </button>
            <button type="button" className="btn btn-sm" disabled={traces.length === 0} onClick={() => void clearAll()}>
              <TrashIcon className="ui-icon" />
              <span>清空</span>
            </button>
          </div>
        </motion.div>

        {/* ACTIVE GATEWAY SESSIONS STRIP */}
        {(sessions.length > 0 || gatewayFilter) && (
          <motion.div className="mon-sessions" variants={viewMotion.indexed} custom={1}>
            <span className="mon-sessions-lbl">活跃网关</span>
            <div className="mon-session-chips">
              {gatewayFilter && !sessions.some((s) => s.id === gatewayFilter) && (
                <button
                  type="button"
                  className="mon-session-chip on"
                  title="该网关会话已退出（点击取消筛选）"
                  onClick={() => setGatewayFilter("")}
                >
                  <span className="mon-sess-dot" />
                  <span className="mon-sess-name">已退出会话</span>
                  <span className="mon-sess-port mono">×</span>
                </button>
              )}
              {sessions.map((s) => {
                const active = gatewayFilter === s.id;
                return (
                  <button
                    key={s.id}
                    type="button"
                    className={`mon-session-chip ${active ? "on" : ""}`}
                    title={`PID ${s.pid} · 端口 ${s.port} · ${s.project || "未知目录"}`}
                    onClick={() => setGatewayFilter(active ? "" : s.id)}
                  >
                    <span className={`mon-sess-dot ${s.connected ? "live" : ""}`} />
                    <span className="mon-sess-name">{s.profile || "未命名"}</span>
                    {s.project && <span className="mon-sess-proj">{shortDir(s.project)}</span>}
                    <span className="mon-sess-port mono">:{s.port}</span>
                  </button>
                );
              })}
            </div>
          </motion.div>
        )}

        {/* FILTER BAR */}
        <motion.div className="mon-filters" variants={viewMotion.indexed} custom={2}>
          <div className="mon-search">
            <SearchIcon className="ui-icon" />
            <input
              type="text"
              placeholder="搜索…"
              value={search}
              onChange={(e) => setSearch(e.target.value)}
            />
          </div>

          <SegControl<StatusFilter>
            value={statusFilter}
            onChange={setStatusFilter}
            options={[
              { value: "all", label: "全部" },
              { value: "active", label: "进行中" },
              { value: "done", label: "成功" },
              { value: "error", label: "错误" },
            ]}
          />

          <button
            type="button"
            className={`mon-toggle-pill ${hideClassifier ? "on" : ""}`}
            onClick={() => setHideClassifier((v) => !v)}
          >
            隐藏分类器
          </button>
          <button
            type="button"
            className={`mon-toggle-pill ${autoFollow ? "on" : ""}`}
            onClick={() => setAutoFollow((v) => !v)}
          >
            跟随最新
          </button>

          <span className="mon-total-hint mono">
            {filtered.length} / {traces.length}
          </span>
        </motion.div>

        {/* MASTER-DETAIL WORKSPACE */}
        <motion.div className="mon-split" variants={viewMotion.indexed} custom={3}>
          {/* LEFT: TRACE LIST */}
          <div key={`${statusFilter}:${gatewayFilter}:${hideClassifier}`} className="mon-list">
            {filtered.length === 0 ? (
              <div className="mon-empty-list">
                {!enabled && traces.length === 0
                  ? "未开启监控"
                  : traces.length === 0
                    ? "等待请求…"
                    : "无匹配请求"}
              </div>
            ) : (
              filtered.map((t) => {
                const isSel = selected?.traceId === t.traceId;
                const statusBadge =
                  t.status === "pending"
                    ? "…"
                    : t.status === "streaming"
                      ? `${t.clientResponseStatus ?? 200}`
                      : `${t.clientResponseStatus ?? "ERR"}`;
                const statusCls =
                  t.status === "error"
                    ? "err"
                    : t.status === "done"
                      ? "ok"
                      : "live";
                return (
                  <button
                    key={t.traceId}
                    type="button"
                    className={`mon-row ${isSel ? "on" : ""}`}
                    onClick={() => setSelectedId(t.traceId)}
                  >
                    <div className="mon-row-top">
                      <span className={`mon-status-badge mono ${statusCls}`}>{statusBadge}</span>
                      <span className="mon-row-model mono" title={t.upstreamModel || t.requestedModel || t.path}>
                        {t.upstreamModel || t.requestedModel || t.path}
                      </span>
                      <span className="mon-row-time mono">{fmtTimeMs(t.startedAt)}</span>
                    </div>
                    <div className="mon-row-mid">
                      <span className="mon-proto-tag">{PROTO_LABEL[t.protocol] ?? t.protocol}</span>
                      {t.isClassifier && <span className="mon-cls-tag">分类器</span>}
                      {t.upstreamRounds.length > 1 && (
                        <span className="mon-round-tag">{t.upstreamRounds.length} 轮</span>
                      )}
                      <span className="mon-row-origin">
                        {t.profile ? `${t.profile}` : ""}
                        {t.cardName ? ` · ${t.cardName}` : ""}
                      </span>
                    </div>
                    <div className="mon-row-bot mono">
                      <span>{fmtLatency(t.elapsedMs)}</span>
                      {t.rateLimitWaitMs > 0 && (
                        <span title="主动速率控制排队等待耗时">限速等 {fmtLatency(t.rateLimitWaitMs)}</span>
                      )}
                      {t.firstTokenMs !== null && <span>TTFT {fmtLatency(t.firstTokenMs)}</span>}
                      {(t.inputTokens > 0 || t.outputTokens > 0) && (
                        <span>
                          ↑{fmtTokens(t.inputTokens)} ↓{fmtTokens(t.outputTokens)}
                        </span>
                      )}
                      <span>{fmtBytes(t.clientBodyBytes)}</span>
                    </div>
                  </button>
                );
              })
            )}
          </div>

          {/* RIGHT: INSPECTOR */}
          <div className="mon-detail">
            {selected && (
              <>
                <div className="mon-detail-head">
                  <div className="mon-detail-title-row">
                    <span className="mon-method mono">{selected.method}</span>
                    <span className="mon-path mono">
                      {selected.path}
                      {selected.query ? `?${selected.query}` : ""}
                    </span>
                    <span
                      className={`mon-status-badge mono ${
                        selected.status === "error"
                          ? "err"
                          : selected.status === "done"
                            ? "ok"
                            : "live"
                      }`}
                    >
                      {selected.status === "pending"
                        ? "等待中"
                        : selected.status === "streaming"
                          ? `${selected.clientResponseStatus ?? 200} 流式`
                          : selected.clientResponseStatus ?? "ERR"}
                    </span>
                  </div>

                  <div className="mon-detail-meta">
                    <span>
                      环境 <b>{selected.profile || "—"}</b>
                    </span>
                    {selected.cardName && (
                      <span>
                        模型卡 <b>{selected.cardName}</b>
                      </span>
                    )}
                    <span>
                      协议 <b>{PROTO_LABEL[selected.protocol] ?? selected.protocol}</b>
                    </span>
                    {selected.upstreamModel && (
                      <span className="mono">
                        模型 <b>{selected.upstreamModel}</b>
                      </span>
                    )}
                    <span className="mono">耗时 {fmtLatency(selected.elapsedMs)}</span>
                    {selected.rateLimitWaitMs > 0 && (
                      <span className="mono">限速等待 {fmtLatency(selected.rateLimitWaitMs)}</span>
                    )}
                    {selected.firstTokenMs !== null && (
                      <span className="mono">首字 {fmtLatency(selected.firstTokenMs)}</span>
                    )}
                    {(selected.inputTokens > 0 || selected.outputTokens > 0) && (
                      <span className="mono">
                        Token ↑{fmtTokens(selected.inputTokens)} ↓{fmtTokens(selected.outputTokens)}
                        {selected.cacheReadTokens > 0 ? ` · 缓存读 ${fmtTokens(selected.cacheReadTokens)}` : ""}
                      </span>
                    )}
                  </div>

                  {selected.error && <div className="mon-error-banner">{selected.error}</div>}

                  <div className="mon-detail-tabs">
                    <SegControl<DetailTab>
                      value={detailTab}
                      onChange={setDetailTab}
                      options={[
                        { value: "overview", label: "预览" },
                        { value: "client_in", label: "入站" },
                        {
                          value: "upstream_out",
                          label:
                            selected.upstreamRounds.length > 1
                              ? `上游 (${selected.upstreamRounds.length})`
                              : "上游",
                        },
                        { value: "upstream_in", label: "返回" },
                        { value: "client_out", label: "出站" },
                      ]}
                    />
                  </div>
                </div>

                {/* 多轮切换器（仅上游/返回且存在多轮时显示） */}
                {(detailTab === "upstream_out" || detailTab === "upstream_in") &&
                  selected.upstreamRounds.length > 1 && (
                    <div className="mon-round-bar">
                      {selected.upstreamRounds.map((r, idx) => (
                        <button
                          key={r.round}
                          type="button"
                          className={`mon-round-btn ${idx === Math.min(roundIdx, selected.upstreamRounds.length - 1) ? "on" : ""}`}
                          onClick={() => setRoundIdx(idx)}
                        >
                          <span>第 {r.round} 轮 · {STAGE_LABEL[r.stage] ?? r.stage}</span>
                          {r.responseStatus !== null && (
                            <span className={`mono ${r.responseStatus >= 400 ? "bad-txt" : ""}`}>
                              {r.responseStatus}
                            </span>
                          )}
                        </button>
                      ))}
                    </div>
                  )}

                <div className="mon-detail-body">
                  {/* TAB: 预览 */}
                  {detailTab === "overview" && (
                    <OverviewPane
                      key={selected.traceId}
                      trace={selected}
                      onJump={setDetailTab}
                      onCopy={copyText}
                    />
                  )}

                  {/* TAB: 入站 */}
                  {detailTab === "client_in" && (
                    <div className="mon-pane-stack">
                      <HeadersDisclosure title="请求头" headers={selected.clientHeaders} />
                      <PayloadViewer
                        key={`${selected.traceId}:client_in`}
                        raw={selected.clientBody}
                        bytes={selected.clientBodyBytes}
                        truncated={selected.clientBodyTruncated}
                        isSseHint={false}
                        emptyText="无请求体"
                        onCopy={copyText}
                      />
                    </div>
                  )}

                  {/* TAB: 上游 */}
                  {detailTab === "upstream_out" && (
                    <div className="mon-pane-stack">
                      {!activeRound ? (
                        <div className="mon-empty-pane">未转发上游</div>
                      ) : (
                        <>
                          <div className="mon-url-bar">
                            <span className="mon-method mono">{activeRound.method}</span>
                            <span className="mon-url-txt mono" title={activeRound.url}>
                              {activeRound.url}
                            </span>
                            <button
                              type="button"
                              className="btn btn-sm"
                              onClick={() => void copyText(activeRound.url, "上游 URL")}
                            >
                              <CopyIcon className="ui-icon" />
                            </button>
                          </div>
                          <HeadersDisclosure title="请求头" headers={activeRound.requestHeaders} />
                          <PayloadViewer
                            key={`${selected.traceId}:upstream_out:${activeRound.round}`}
                            raw={activeRound.requestBody}
                            bytes={activeRound.requestBodyBytes}
                            truncated={activeRound.requestBodyTruncated}
                            isSseHint={false}
                            emptyText="无请求体"
                            onCopy={copyText}
                          />
                        </>
                      )}
                    </div>
                  )}

                  {/* TAB: 返回 */}
                  {detailTab === "upstream_in" && (
                    <div className="mon-pane-stack">
                      {!activeRound ? (
                        <div className="mon-empty-pane">无响应</div>
                      ) : (
                        <>
                          <div className="mon-resp-meta mono">
                            <span>HTTP {activeRound.responseStatus ?? "等待中…"}</span>
                            {activeRound.responseElapsedMs !== null && (
                              <span>首包 {fmtLatency(activeRound.responseElapsedMs)}</span>
                            )}
                            <span>{STAGE_LABEL[activeRound.stage] ?? activeRound.stage}</span>
                          </div>
                          <HeadersDisclosure title="响应头" headers={activeRound.responseHeaders} />
                          <PayloadViewer
                            key={`${selected.traceId}:upstream_in:${activeRound.round}`}
                            raw={activeRound.responseBody}
                            bytes={activeRound.responseBodyBytes}
                            truncated={activeRound.responseBodyTruncated}
                            isSseHint={
                              selected.isStreaming ||
                              activeRound.responseHeaders.some(
                                ([k, v]) =>
                                  k.toLowerCase() === "content-type" &&
                                  v.toLowerCase().includes("text/event-stream"),
                              )
                            }
                            emptyText="等待响应…"
                            onCopy={copyText}
                          />
                        </>
                      )}
                    </div>
                  )}

                  {/* TAB: 出站 */}
                  {detailTab === "client_out" && (
                    <div className="mon-pane-stack">
                      <HeadersDisclosure title="响应头" headers={selected.clientResponseHeaders} />
                      <PayloadViewer
                        key={`${selected.traceId}:client_out`}
                        raw={selected.clientResponseBody}
                        bytes={selected.clientResponseBodyBytes}
                        truncated={selected.clientResponseBodyTruncated}
                        isSseHint={
                          selected.isStreaming ||
                          selected.clientResponseHeaders.some(
                            ([k, v]) =>
                              k.toLowerCase() === "content-type" &&
                              v.toLowerCase().includes("text/event-stream"),
                          )
                        }
                        emptyText="等待响应…"
                        onCopy={copyText}
                      />
                    </div>
                  )}
                </div>
              </>
            )}
          </div>
        </motion.div>
      </div>
    </div>
  );
}
