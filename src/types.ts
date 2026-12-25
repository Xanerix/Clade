// 与 src-tauri/src/core.rs 的数据结构一一对应

export type Switch = "on" | "off";
export type Switches = Record<string, Switch>;

export type AssetKind = "skills" | "plugins" | "mcp";
export type Assets = Record<AssetKind, string[]>;
export type ListOverride = { add: string[]; exclude: string[] };

export type SharedKey = "projects" | "sessions" | "fileHistory" | "plugins" | "mods";
export type Shared = Record<SharedKey, boolean>;
export type SharedOverrides = Record<SharedKey, boolean | null>;

export type PromptPolicy = { mode: "keep" } | { mode: "strip" } | { mode: "custom"; text: string };

export const promptPolicyLabel = (p: PromptPolicy | null | undefined, fallback: string) => {
  if (!p) return fallback;
  if (p.mode === "keep") return "保留";
  if (p.mode === "strip") return "剥离";
  return "自定义";
};

export type Global = {
  assets: Assets;
  shared: Shared;
  switches: Switches;
  proxy: Switch | null;
  proxyUrl?: string;
  classifierPrompt: string;
  systemPromptPolicy?: PromptPolicy | null;
  preserveMemoryPrompt: boolean;
  systemReminderPolicy?: PromptPolicy | null;
  inheritClaudeMd: boolean;
  skipPermissions: boolean;
  skipWebFetchPreflight: boolean;
};

export type Auth = "bearer" | "x-api-key";
export type ApiFormat = "anthropic" | "openai_chat" | "openai_responses" | "gemini_native";
export type CardKind = "api" | "official" | "openai_oauth" | "openai_siwc" | "antigravity" | "ai_studio";
export type CardModel = { id: string; context: number; rateLimit?: RateLimit | null };
/** AI Studio 油猴桥接在线浏览器标签页 */
export type AiStudioBridgeClient = {
  clientId: string;
  email: string;
  authUser: number;
  tier: string;
  hasApiKey: boolean;
  hasWaa: boolean;
  ready: boolean;
  pageUrl: string;
  lastSeenMs: number;
};

/** AI Studio 本机油猴 Bridge 运行状态 */
export type AiStudioBridgeStatus = {
  running: boolean;
  port: number;
  clients: AiStudioBridgeClient[];
};
export type RateLimit = {
  rpm?: number | null;
  tpm?: number | null;
  maxConcurrency?: number | null;
  minIntervalMs?: number | null;
};

export const rateLimitCount = (rl: RateLimit | null | undefined): number => {
  if (!rl) return 0;
  let n = 0;
  if (rl.rpm != null) n++;
  if (rl.tpm != null) n++;
  if (rl.maxConcurrency != null) n++;
  if (rl.minIntervalMs != null) n++;
  return n;
};

export const rateLimitSummary = (rl: RateLimit | null | undefined): string => {
  if (!rl) return "";
  const parts: string[] = [];
  if (rl.rpm != null) parts.push(`RPM ${rl.rpm}`);
  if (rl.minIntervalMs != null) parts.push(`间隔 ${rl.minIntervalMs}ms`);
  if (rl.maxConcurrency != null) parts.push(`并发 ${rl.maxConcurrency}`);
  if (rl.tpm != null) parts.push(`TPM ${rl.tpm}`);
  return parts.join(" · ");
};

export const cardRateLimitCount = (c: Card): number =>
  rateLimitCount(c.rateLimit) + c.modelList.filter((m) => rateLimitCount(m.rateLimit) > 0).length;

export const cardRateLimitSummary = (c: Card): string => {
  const parts: string[] = [];
  const cardPart = rateLimitSummary(c.rateLimit);
  if (cardPart) parts.push(`默认：${cardPart}`);
  const modelParts = c.modelList
    .map((m) => {
      const s = rateLimitSummary(m.rateLimit);
      return s ? `${m.id}（${s}）` : "";
    })
    .filter(Boolean);
  if (modelParts.length > 0) parts.push(`按模型：${modelParts.join("；")}`);
  return parts.join("\n");
};

export type Card = {
  id: string;
  name: string;
  kind: CardKind;
  protocol: ApiFormat;
  clientHeaderPreset?: "claude_code" | "codex_cli" | "gemini_cli" | "minimal";
  baseUrl: string;
  auth: Auth;
  modelList: CardModel[];
  codexFastModels?: string[];
  stripSystemPrompt?: boolean | null;
  systemPromptPolicy?: PromptPolicy | null;
  preserveMemoryPrompt?: boolean | null;
  systemReminderPolicy?: PromptPolicy | null;
  rateLimit?: RateLimit | null;
  bufferedResponses?: boolean;
};

export type Mode = "direct" | "aggregate";
export type SlotKey = "main" | "sonnet" | "opus" | "fable" | "haiku";
/** 哪张卡的哪个模型；id 为空表示没选。直连模式下 card 不看 */
export type Pick = { card: string; id: string };

export type Profile = {
  name: string;
  mode: Mode;
  card: string;
  cards: string[];
  models: Record<SlotKey, Pick>;
  classifierModel: Pick;
  webSearchModel: Pick;
  webFetchModel: Pick;
  compactModel: Pick;
  classifierPrompt: string | null;
  systemPromptPolicy?: PromptPolicy | null;
  preserveMemoryPrompt?: boolean | null;
  systemReminderPolicy?: PromptPolicy | null;
  compat: string[];
  assets: Record<AssetKind, ListOverride>;
  shared: SharedOverrides;
  switches: Switches;
  inheritSettings: boolean;
  writebackUiPrefs: boolean;
  inheritClaudeMd: boolean | null;
  skipPermissions: boolean | null;
  claudeMdExcludes: string[];
  disableAutoMode: Switch | null;
  disableBypassMode: Switch | null;
  hideAttribution: Switch | null;
};

export type SwitchDef = { key: string; group: string; label: string; note: string };

export type GlobalPolicyState = {
  disableAutoMode: boolean;
  disableBypassMode: boolean;
  hideAttribution: boolean;
};

export type State = {
  root: string;
  global: Global;
  cards: Card[];
  profiles: Profile[];
  library: Assets;
  hasKey: Record<string, boolean>;
  conflictEnv: string[];
  switches: { global: SwitchDef[]; profile: SwitchDef[]; compat: SwitchDef[] };
  systemProxy: string | null;
  defaultClassifierPrompt: string;
  globalPolicy: GlobalPolicyState;
  claudePath: string | null;
  hasWinget: boolean;
};

export type AuthStatus = {
  loggedIn: boolean;
  email: string;
  orgName: string;
  subscriptionType: string;
  bridgeReady?: boolean;
  planUsageEnabled?: boolean;
  savedClient?: boolean;
};
export type DeviceFlowStart = {
  deviceAuthId: string;
  userCode: string;
  verificationUri: string;
  expiresIn: number;
  interval: number;
};

export type DirCheck = { nestedClaudeMd: string[]; scratchpadSkipped: boolean };

export const DEFAULT_CONTEXT = 200000;
export const CONTEXT_1M = 1000000;

export const SLOT_KEYS: SlotKey[] = ["main", "sonnet", "opus", "fable", "haiku"];

export const ASSET_LABEL: Record<AssetKind, string> = { skills: "Skills", plugins: "插件", mcp: "MCP" };

export const SHARED_KEYS: SharedKey[] = ["projects", "sessions", "fileHistory", "plugins", "mods"];

export const SHARED_LABEL: Record<SharedKey, string> = {
  projects: "projects（会话记录、项目记忆）",
  sessions: "sessions（共享会话池，实验性）",
  fileHistory: "file-history（文件检查点）",
  plugins: "plugins（已安装插件缓存与状态栏）",
  mods: "mods（本地扩展模块）",
};

export const SHARED_INFO: Record<SharedKey, { dir: string; desc: string }> = {
  projects: { dir: "projects", desc: "会话记录、项目记忆" },
  sessions: { dir: "sessions", desc: "共享会话池（实验性）" },
  fileHistory: { dir: "file-history", desc: "文件检查点" },
  plugins: { dir: "plugins", desc: "已安装插件缓存与状态栏" },
  mods: { dir: "mods", desc: "本地扩展模块" },
};

export const API_FORMAT_LABEL: Record<ApiFormat, string> = {
  anthropic: "Anthropic",
  openai_chat: "OpenAI Chat",
  openai_responses: "OpenAI Responses",
  gemini_native: "Gemini Native",
};

export const isLoginCardKind = (k: CardKind) =>
  k === "official" || k === "openai_oauth" || k === "openai_siwc" || k === "antigravity" || k === "ai_studio";

export const blankCard = (): Card => ({
  id: "",
  name: "",
  kind: "api",
  protocol: "anthropic",
  baseUrl: "",
  auth: "bearer",
  modelList: [],
});

export const blankPick = (): Pick => ({ card: "", id: "" });

/** 当前模式下是否用到这张卡（和 core.rs 的 Profile::uses 一致） */
export const usesCard = (p: Profile, id: string) => (p.mode === "direct" ? p.card === id : p.cards.includes(id));

const blankOverride = (): ListOverride => ({ add: [], exclude: [] });

export const blankProfile = (): Profile => ({
  name: "",
  mode: "direct",
  card: "",
  cards: [],
  models: Object.fromEntries(SLOT_KEYS.map((k) => [k, blankPick()])) as Record<SlotKey, Pick>,
  classifierModel: blankPick(),
  webSearchModel: blankPick(),
  webFetchModel: blankPick(),
  compactModel: blankPick(),
  classifierPrompt: null,
  systemPromptPolicy: null,
  preserveMemoryPrompt: null,
  systemReminderPolicy: null,
  compat: [],
  assets: { skills: blankOverride(), plugins: blankOverride(), mcp: blankOverride() },
  shared: { projects: null, sessions: null, fileHistory: null, plugins: null, mods: null },
  switches: {},
  inheritSettings: true,
  writebackUiPrefs: false,
  inheritClaudeMd: null,
  skipPermissions: null,
  claudeMdExcludes: [],
  disableAutoMode: null,
  disableBypassMode: null,
  hideAttribution: null,
});

export type UsageWindow = { label: string; percent: number; resetsAt: string };
export type Usage = { windows: UsageWindow[]; fetchedAtMs: number; credentialExpiresAt: string };

// ---------- 用量记录与统计 ----------

export type ModelPrice = {
  modelId: string;
  displayName: string;
  inputPerMillion: number;
  outputPerMillion: number;
  cacheReadPerMillion: number;
  cacheCreationPerMillion: number;
  isCustom: boolean;
};

export type UsageFilter = {
  startMs?: number | null;
  endMs?: number | null;
  profile?: string | null;
  cardId?: string | null;
  model?: string | null;
  source?: string | null;
  includeClassifier?: boolean | null;
  onlyErrors?: boolean | null;
  search?: string | null;
};

export type UsageOverview = {
  totalRequests: number;
  successRequests: number;
  errorRequests: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  totalTokens: number;
  cacheHitRate: number;
  totalCostUsd: number;
  avgLatencyMs: number;
};

export type UsageTrendPoint = {
  bucket: string;
  requests: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  totalTokens: number;
  cacheHitRate: number;
  costUsd: number;
};

export type UsageBreakdownRow = {
  key: string;
  label: string;
  requests: number;
  errorRequests: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  totalTokens: number;
  cacheHitRate: number;
  costUsd: number;
  avgLatencyMs: number;
  share: number;
};

export type UsageDashboard = {
  overview: UsageOverview;
  granularity: "hour" | "day" | string;
  trend: UsageTrendPoint[];
  byModel: UsageBreakdownRow[];
  byCard: UsageBreakdownRow[];
  byProfile: UsageBreakdownRow[];
  byProject: UsageBreakdownRow[];
  availableProfiles: string[];
  availableCards: [string, string][];
  availableModels: string[];
};

export type UsageLogRow = {
  id: string;
  source: string;
  createdAt: number;
  profile: string;
  cardId: string;
  cardName: string;
  model: string;
  protocol: string;
  project: string;
  sessionId: string;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  totalTokens: number;
  costUsd: number;
  statusCode: number;
  latencyMs: number;
  firstTokenMs: number | null;
  isStreaming: boolean;
  isClassifier: boolean;
  errorMessage: string | null;
};

export type UsageLogsPage = {
  total: number;
  items: UsageLogRow[];
};

export type SyncSummary = {
  filesScanned: number;
  imported: number;
  skipped: number;
  errors: string[];
};

// ---------- 网关实时监控 ----------

export type LiveGatewaySession = {
  id: string;
  pid: number;
  port: number;
  profile: string;
  project: string;
  startedAt: number;
  connected: boolean;
};

export type UpstreamRound = {
  round: number;
  stage: string;
  startedAt: number;
  method: string;
  url: string;
  requestHeaders: [string, string][];
  requestBody: string;
  requestBodyBytes: number;
  requestBodyTruncated: boolean;
  responseStatus: number | null;
  responseHeaders: [string, string][];
  responseBody: string;
  responseBodyBytes: number;
  responseBodyTruncated: boolean;
  responseElapsedMs: number | null;
};

export type MonitorTraceStatus = "pending" | "streaming" | "done" | "error";

export type MonitorTrace = {
  traceId: string;
  gatewayId: string;
  profile: string;
  project: string;
  startedAt: number;
  updatedAt: number;
  status: MonitorTraceStatus;
  method: string;
  path: string;
  query: string | null;
  requestedModel: string;
  upstreamModel: string;
  cardId: string;
  cardName: string;
  protocol: string;
  isClassifier: boolean;
  isStreaming: boolean;
  clientHeaders: [string, string][];
  clientBody: string;
  clientBodyBytes: number;
  clientBodyTruncated: boolean;
  upstreamRounds: UpstreamRound[];
  clientResponseStatus: number | null;
  clientResponseHeaders: [string, string][];
  clientResponseBody: string;
  clientResponseBodyBytes: number;
  clientResponseBodyTruncated: boolean;
  elapsedMs: number | null;
  firstTokenMs: number | null;
  rateLimitWaitMs: number;
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens: number;
  cacheCreationTokens: number;
  error: string | null;
};

export type MonitorSnapshot = {
  enabled: boolean;
  sessions: LiveGatewaySession[];
  traces: MonitorTrace[];
};

export type MonitorPush =
  | { kind: "sessions"; sessions: LiveGatewaySession[] }
  | { kind: "traces"; traces: MonitorTrace[] }
  | { kind: "cleared" };
