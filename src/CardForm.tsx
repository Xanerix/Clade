import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { ask } from "@tauri-apps/plugin-dialog";
import { AnimatePresence, motion } from "motion/react";
import { createDirectionalVariants, TRANSITION_INDICATOR, type SlideMotion } from "./motion";
import {
  API_FORMAT_LABEL,
  blankCard,
  cardRateLimitCount,
  CONTEXT_1M,
  DEFAULT_CONTEXT,
  isLoginCardKind,
  rateLimitCount,
  usesCard,
  type AiStudioBridgeClient,
  type AiStudioBridgeStatus,
  type ApiFormat,
  type AuthStatus,
  type Card,
  type CardModel,
  type DeviceFlowStart,
  type RateLimit,
  type State,
  type Usage,
} from "./types";
import { CheckIcon, CloseIcon } from "./icons";
import { CollapseBox, ModalDialog, MsgLine, SettingRow, ToggleSwitch, UsagePanel, type Msg } from "./ui";

type Props = {
  state: State;
  card: Card | null; // null = 新建
  cachedAuth?: AuthStatus | null;
  cachedUsage?: Usage | null;
  onAuthUpdated?: (id: string, st: AuthStatus) => void;
  onUsageUpdated?: (id: string, u: Usage) => void;
  onSaved: (id: string | null, text: string) => Promise<void>;
  onClose: () => void;
};

type ModalTab = "base" | "models" | "rateLimit";
const MODAL_TAB_INDEX: Record<ModalTab, number> = { base: 0, models: 1, rateLimit: 2 };

type ModelCatalog = { models: string[]; fast: Record<string, string> };

function fastLabel(description?: string) {
  const multiplier = description?.match(/\b(\d+(?:\.\d+)?)\s*[x×]/i)?.[1];
  return multiplier ? `Fast ${multiplier}×` : "Fast";
}

function withFastModel(card: Card, id: string, enabled: boolean) {
  const models = new Set(card.codexFastModels);
  if (enabled) models.add(id);
  else models.delete(id);
  const next = { ...card };
  if (models.size) next.codexFastModels = [...models].sort();
  else delete next.codexFastModels;
  return next;
}

export default function CardForm({
  state,
  card,
  cachedAuth,
  cachedUsage,
  onAuthUpdated,
  onUsageUpdated,
  onSaved,
  onClose,
}: Props) {
  const isNew = card === null;
  const initialJson = useMemo(() => JSON.stringify(card ?? blankCard()), [card]);
  const [form, setForm] = useState<Card>(card ? structuredClone(card) : blankCard());
  const [tab, setTab] = useState<ModalTab>("base");
  const tabMotionRef = useRef<SlideMotion>({ axis: "x", dir: 1 });
  const tabMotion = useMemo(
    () =>
      createDirectionalVariants(() => tabMotionRef.current, {
        enterOffsetX: 20,
        exitOffsetX: 14,
        enterDuration: 0.26,
        exitDuration: 0.15,
        enterDelay: 0.015,
        enterStagger: 0.035,
        exitStagger: 0.02,
      }),
    [],
  );
  const switchTab = (next: ModalTab) => {
    if (next === tab) return;
    tabMotionRef.current = {
      axis: "x",
      dir: MODAL_TAB_INDEX[next] > MODAL_TAB_INDEX[tab] ? 1 : -1,
    };
    setTab(next);
  };
  const [key, setKey] = useState("");
  const [fetched, setFetched] = useState<string[]>([]);
  const [fastTiers, setFastTiers] = useState(new Map<string, string>());
  const [manual, setManual] = useState("");
  const [fetching, setFetching] = useState(false);
  const [auth, setAuth] = useState<AuthStatus | "loading" | null>(cachedAuth ?? null);
  const [browserWaiting, setBrowserWaiting] = useState(false);
  const [device, setDevice] = useState<DeviceFlowStart | null>(null);
  const [msg, setMsg] = useState<Msg>(null);
  const [aiBridge, setAiBridge] = useState<AiStudioBridgeStatus | null>(null);
  const [aiBridgeLoading, setAiBridgeLoading] = useState(false);
  const [aiBinding, setAiBinding] = useState(false);
  const [fetchedContext, setFetchedContext] = useState<Record<string, number>>({});
  const [modelRlOpen, setModelRlOpen] = useState<string[]>(() =>
    (card?.modelList ?? []).filter((m) => rateLimitCount(m.rateLimit) > 0).map((m) => m.id),
  );
  const closingRef = useRef(false);
  const idInputRef = useRef<HTMLInputElement>(null);
  const baseUrlInputRef = useRef<HTMLInputElement>(null);

  const official = form.kind === "official";
  const openaiOauth = form.kind === "openai_oauth";
  const openaiSiwc = form.kind === "openai_siwc";
  const antigravity = form.kind === "antigravity";
  const aiStudio = form.kind === "ai_studio";
  const isApi = form.kind === "api";
  const isLoginCard = isLoginCardKind(form.kind);
  const isAnthropic = form.protocol === "anthropic";
  const hasKey = card ? state.hasKey[card.id] : false;
  const users = card ? state.profiles.filter((p) => usesCard(p, card.id)).map((p) => p.name) : [];
  const dirty = JSON.stringify(form) !== initialJson || (isApi && key !== "");

  const requestClose = useCallback(async () => {
    if (!dirty) {
      onClose();
      return;
    }
    if (closingRef.current) return;
    closingRef.current = true;
    try {
      const ok = await ask("当前模型卡有未保存的改动，关闭后将丢失。", {
        title: "放弃未保存的改动？",
        kind: "warning",
        okLabel: "放弃改动",
        cancelLabel: "取消",
      });
      if (ok) onClose();
    } finally {
      closingRef.current = false;
    }
  }, [dirty, onClose]);

  const set = <K extends keyof Card>(k: K, v: Card[K]) => setForm((f) => ({ ...f, [k]: v }));
  const inList = (id: string) => form.modelList.some((m) => m.id === id);
  const addModel = (id: string) =>
    setForm((f) =>
      f.modelList.some((m) => m.id === id)
        ? f
        : { ...f, modelList: [...f.modelList, { id, context: fetchedContext[id] ?? DEFAULT_CONTEXT }] },
    );
  const removeModel = (id: string) => {
    setForm((f) => ({ ...withFastModel(f, id, false), modelList: f.modelList.filter((m) => m.id !== id) }));
    setModelRlOpen((prev) => prev.filter((x) => x !== id));
  };
  const fastButton = (id: string) => {
    const active = form.codexFastModels?.includes(id) ?? false;
    const unsupported = fetched.includes(id) && !fastTiers.has(id);
    return (
      <button
        type="button"
        className={`ctx-btn fast-btn ${active ? "active" : ""}`}
        aria-label={`${id} 的 Codex Fast 模式`}
        aria-pressed={active}
        disabled={unsupported && !active}
        title={unsupported ? "上游未列出此模型的 Fast 档位" : active ? "关闭 Fast，恢复默认速度" : "启用 Fast，可能增加额度消耗"}
        onClick={() => setForm((f) => withFastModel(f, id, !active))}
      >
        {active && <CheckIcon />}
        {fastLabel(fastTiers.get(id))}
      </button>
    );
  };
  const setContext = (id: string, context: number) =>
    setForm((f) => ({ ...f, modelList: f.modelList.map((m): CardModel => (m.id === id ? { ...m, context } : m)) }));
  const patchRateLimit = (cur: RateLimit | null | undefined, field: keyof RateLimit, raw: string): RateLimit | undefined => {
    const next: RateLimit = { ...(cur ?? {}) };
    const trimmed = raw.trim();
    if (trimmed === "") {
      delete next[field];
    } else {
      const n = Math.floor(Number(trimmed));
      if (!Number.isFinite(n)) return cur ?? undefined;
      next[field] = n;
    }
    return rateLimitCount(next) === 0 ? undefined : next;
  };
  const setRateLimitField = (field: keyof RateLimit, raw: string) => {
    setForm((f) => {
      const next = patchRateLimit(f.rateLimit, field, raw);
      if (!next) {
        const copy = { ...f };
        delete copy.rateLimit;
        return copy;
      }
      return { ...f, rateLimit: next };
    });
  };
  const setModelRateLimitField = (modelId: string, field: keyof RateLimit, raw: string) => {
    setForm((f) => ({
      ...f,
      modelList: f.modelList.map((m): CardModel => {
        if (m.id !== modelId) return m;
        const next = patchRateLimit(m.rateLimit, field, raw);
        if (!next) {
          const copy = { ...m };
          delete copy.rateLimit;
          return copy;
        }
        return { ...m, rateLimit: next };
      }),
    }));
  };
  const removeModelRateLimit = (modelId: string) => {
    setModelRlOpen((prev) => prev.filter((x) => x !== modelId));
    setForm((f) => ({
      ...f,
      modelList: f.modelList.map((m): CardModel => {
        if (m.id !== modelId) return m;
        const copy = { ...m };
        delete copy.rateLimit;
        return copy;
      }),
    }));
  };
  const clearRateLimit = () => {
    setModelRlOpen([]);
    setForm((f) => {
      const copy: Card = {
        ...f,
        modelList: f.modelList.map((m): CardModel => {
          if (!m.rateLimit) return m;
          const mc = { ...m };
          delete mc.rateLimit;
          return mc;
        }),
      };
      delete copy.rateLimit;
      return copy;
    });
  };
  const fail = (e: unknown) => setMsg({ text: String(e), bad: true });

  async function refreshAuth() {
    if (!card) return;
    setAuth("loading");
    try {
      const st = await invoke<AuthStatus>("card_status", { id: card.id });
      setAuth(st);
      onAuthUpdated?.(card.id, st);
    } catch (e) {
      setAuth(null);
      fail(e);
    }
  }

  useEffect(() => {
    if (card && isLoginCardKind(card.kind) && !cachedAuth) {
      refreshAuth();
    }
    return () => {
      if (card?.kind === "openai_oauth") {
        void invoke("openai_cancel_login");
      } else if (card?.kind === "openai_siwc") {
        void invoke("openai_siwc_cancel_login");
      } else if (card?.kind === "antigravity") {
        void invoke("antigravity_cancel_login");
      }
    };
  }, []);

  // AI Studio 卡：打开弹窗后自动轮询油猴桥接在线标签页（未全部就绪时 1.5s 快速刷新，就绪后降频到 5s）
  useEffect(() => {
    if (!aiStudio || isNew) return;
    let cancelled = false;
    let timer = 0;
    const schedule = (delayMs: number) => {
      timer = window.setTimeout(() => void poll(), delayMs);
    };
    const poll = async () => {
      let fast = true;
      try {
        const st = await invoke<AiStudioBridgeStatus>("aistudio_bridge_status");
        if (!cancelled) {
          setAiBridge(st);
          fast = st.clients.length === 0 || st.clients.some((c) => !c.ready || !c.email);
        }
      } catch {
        // 静默忽略轮询期间的瞬时错误
      }
      if (!cancelled) schedule(fast ? 1500 : 5000);
    };
    void poll();
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [aiStudio, isNew]);

  // 设备码登录轮询
  useEffect(() => {
    if (!device || !card) return;
    let cancelled = false;
    const intervalMs = Math.max(device.interval, 5) * 1000;
    const timer = window.setInterval(async () => {
      if (cancelled) return;
      try {
        const res = await invoke<AuthStatus | null>("openai_device_poll", {
          id: card.id,
          deviceAuthId: device.deviceAuthId,
          userCode: device.userCode,
        });
        if (cancelled) return;
        if (res) {
          setDevice(null);
          setAuth(res);
          onAuthUpdated?.(card.id, res);
          setMsg({ text: `登录成功：${res.email || res.orgName || card.id}` });
        }
      } catch (e) {
        if (cancelled) return;
        setDevice(null);
        fail(e);
      }
    }, intervalMs);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [device, card]);

  async function save(keyArg: string | null) {
    if (isNew && !form.id.trim()) {
      switchTab("base");
      window.setTimeout(() => idInputRef.current?.focus(), 0);
      fail("请填写模型卡 ID");
      return;
    }
    if (isApi && !form.baseUrl.trim()) {
      switchTab("base");
      window.setTimeout(() => baseUrlInputRef.current?.focus(), 0);
      fail("请填写 Base URL");
      return;
    }
    if (!official) {
      const checks: [keyof RateLimit, string][] = [
        ["rpm", "每分钟请求数（RPM）"],
        ["minIntervalMs", "最小请求间隔（ms）"],
        ["maxConcurrency", "最大并发数"],
        ["tpm", "每分钟 Token 数（TPM）"],
      ];
      const checkRl = (rl: RateLimit | null | undefined, prefix: string): string | null => {
        if (!rl) return null;
        for (const [k, label] of checks) {
          const val = rl[k];
          if (val != null && (!Number.isInteger(val) || val <= 0)) {
            return `${prefix}${label}须为大于 0 的整数，留空表示不限制`;
          }
        }
        return null;
      };
      const cardErr = checkRl(form.rateLimit, "");
      if (cardErr) {
        switchTab("rateLimit");
        fail(cardErr);
        return;
      }
      for (const m of form.modelList) {
        const mErr = checkRl(m.rateLimit, `模型 ${m.id} 的`);
        if (mErr) {
          switchTab("rateLimit");
          fail(mErr);
          return;
        }
      }
    }
    try {
      await invoke("save_card", { card: form, key: keyArg, isNew });
      await onSaved(form.id, keyArg === "" ? `已清除 ${form.id} 的 API key` : `已保存模型卡 ${form.id}`);
    } catch (e) {
      fail(e);
    }
  }

  async function clearSavedKey() {
    const ok = await ask(`确定要从 Windows 凭据管理器中清除模型卡 ${form.id} 已保存的 API Key 吗？`, {
      title: "清除已保存 Key？",
      kind: "warning",
      okLabel: "清除",
      cancelLabel: "取消",
    });
    if (!ok) return;
    await save("");
  }

  async function fetchModels() {
    setFetching(true);
    try {
      if (aiStudio) {
        const list = await invoke<CardModel[]>("aistudio_fetch_models", { id: form.id });
        setFetchedContext(Object.fromEntries(list.map((m) => [m.id, m.context])));
        setFetched(list.map((m) => m.id));
        setMsg({ text: list.length ? `拉到 ${list.length} 个模型，点击勾选加入清单` : "AI Studio 没有返回可用模型" });
        return;
      }
      const { models: list, fast } = await invoke<ModelCatalog>("fetch_models", {
        baseUrl: form.baseUrl,
        protocol: form.protocol,
        clientHeaderPreset: isApi ? form.clientHeaderPreset : undefined,
        auth: isAnthropic ? form.auth : "bearer",
        key,
        cardId: form.id,
      });
      setFastTiers(new Map(Object.entries(fast)));
      setFetched(list);
      setMsg({ text: list.length ? `拉到 ${list.length} 个模型，点击勾选加入清单` : "服务商没有返回任何模型" });
    } catch (e) {
      fail(e);
    } finally {
      setFetching(false);
    }
  }

  async function refreshAiBridge() {
    setAiBridgeLoading(true);
    try {
      const st = await invoke<AiStudioBridgeStatus>("aistudio_bridge_status");
      setAiBridge(st);
    } catch (e) {
      fail(e);
    } finally {
      setAiBridgeLoading(false);
    }
  }

  async function copyAiUserscript() {
    try {
      const script = await invoke<string>("aistudio_userscript");
      await navigator.clipboard.writeText(script);
      setMsg({ text: "已复制油猴脚本，请在 Tampermonkey / Violentmonkey 中新建脚本粘贴保存，然后打开或刷新 AI Studio 页面" });
    } catch (e) {
      fail(e);
    }
  }

  async function openAiStudioPage() {
    try {
      await invoke("open_url", { url: "https://aistudio.google.com/prompts/new_chat" });
    } catch (e) {
      fail(e);
    }
  }

  async function bindAiClient(client: AiStudioBridgeClient) {
    if (!card) return;
    setAiBinding(true);
    try {
      const st = await invoke<AuthStatus>("aistudio_bind_account", {
        id: card.id,
        email: client.email,
        authUser: client.authUser,
        tier: client.tier || null,
      });
      setAuth(st);
      onAuthUpdated?.(card.id, st);
      setMsg({ text: `已绑定浏览器账号 ${st.email || "/u/" + client.authUser}` });
    } catch (e) {
      fail(e);
    } finally {
      setAiBinding(false);
    }
  }

  async function login() {
    setAuth("loading");
    setMsg({ text: "已在新窗口里运行登录，在浏览器里完成授权；窗口关掉后自动刷新" });
    try {
      const st = await invoke<AuthStatus>("card_login", { id: form.id });
      setAuth(st);
      onAuthUpdated?.(form.id, st);
      setMsg(st.loggedIn ? { text: `登录成功：${st.email}` } : { text: "登录没有成功", bad: true });
    } catch (e) {
      setAuth(null);
      fail(e);
    }
  }

  async function openaiBrowserLogin() {
    setDevice(null);
    setBrowserWaiting(true);
    setAuth("loading");
    setMsg({ text: "已打开浏览器，请完成 ChatGPT 登录授权（回调监听 localhost:1455）" });
    try {
      const st = await invoke<AuthStatus>("openai_browser_login", { id: form.id });
      setAuth(st);
      onAuthUpdated?.(form.id, st);
      setMsg(st.loggedIn ? { text: `登录成功：${st.email || st.orgName}` } : { text: "登录没有成功", bad: true });
    } catch (e) {
      await refreshAuth();
      fail(e);
    } finally {
      setBrowserWaiting(false);
    }
  }

  async function openaiSiwcBrowserLogin(fresh = false, forceConsent = false) {
    setBrowserWaiting(true);
    setAuth("loading");
    setMsg({
      text: fresh
        ? "已打开浏览器，请使用要绑定的 ChatGPT 账号完成 Sign in with ChatGPT 授权"
        : forceConsent
          ? "已打开浏览器，请确认授予 ChatGPT 套餐用量权限"
          : "已打开浏览器，请完成 Sign in with ChatGPT 授权（127.0.0.1 本地回调）",
    });
    try {
      const st = await invoke<AuthStatus>("openai_siwc_browser_login", {
        id: form.id,
        fresh,
        forceConsent,
      });
      setAuth(st);
      onAuthUpdated?.(form.id, st);
      if (!st.loggedIn) {
        setMsg({ text: "登录没有成功", bad: true });
      } else if (st.planUsageEnabled === false) {
        setMsg({
          text: `已登录 ${st.email || st.orgName}，但未授权使用 ChatGPT 套餐，请点击「授权套餐」重新确认`,
          bad: true,
        });
      } else {
        setMsg({ text: `登录成功：${st.email || st.orgName}` });
      }
    } catch (e) {
      await refreshAuth();
      fail(e);
    } finally {
      setBrowserWaiting(false);
    }
  }

  async function antigravityBrowserLogin() {
    setBrowserWaiting(true);
    setAuth("loading");
    setMsg({ text: "已打开浏览器，请完成 Google 账号 Antigravity 登录授权" });
    try {
      const st = await invoke<AuthStatus>("antigravity_browser_login", { id: form.id });
      setAuth(st);
      onAuthUpdated?.(form.id, st);
      setMsg(st.loggedIn ? { text: `登录成功：${st.email || st.orgName}` } : { text: "登录没有成功", bad: true });
    } catch (e) {
      await refreshAuth();
      fail(e);
    } finally {
      setBrowserWaiting(false);
    }
  }

  async function openaiDeviceLogin() {
    setBrowserWaiting(false);
    setMsg(null);
    try {
      const started = await invoke<DeviceFlowStart>("openai_device_start");
      setDevice(started);
      setMsg({ text: `请打开 ${started.verificationUri} 并输入设备码 ${started.userCode}，授权完成后自动刷新` });
    } catch (e) {
      fail(e);
    }
  }

  async function logout() {
    const ok = await ask("用这张卡的所有环境都会变成未登录。", {
      title: `退出 ${form.id} 的登录？`,
      kind: "warning",
      okLabel: "退出登录",
      cancelLabel: "取消",
    });
    if (!ok) return;
    try {
      await invoke("card_logout", { id: form.id });
    } catch (e) {
      fail(e);
    } finally {
      await refreshAuth();
    }
  }

  async function remove() {
    if (!card) return;
    const what = official
      ? `如果还登录着，会先退出登录（服务器作废这次登录的 token），再删掉卡目录 ${state.root}\\Cards\\${card.id}。退出失败就不删。`
      : openaiOauth
        ? "会退出登录并从 Windows 凭据管理器里删掉这张卡的 OpenAI 登录凭据。"
        : openaiSiwc
          ? "会尝试撤销远端授权，并从 Windows 凭据管理器里删掉这张卡的 ChatGPT (SIWC) 客户端注册与登录凭据。"
          : antigravity
          ? "会尝试撤销服务器端授权，并从 Windows 凭据管理器里删掉这张卡的 Antigravity 登录凭据。"
          : aiStudio
            ? "会从 Windows 凭据管理器里删掉这张卡绑定的 AI Studio 账号信息。"
            : "会同时从凭据管理器里删掉这张卡的 API key。";
    const ok = await ask(what, { title: `删除模型卡 ${card.id}？`, kind: "warning", okLabel: "删除", cancelLabel: "取消" });
    if (!ok) return;
    try {
      await invoke("delete_card", { id: card.id });
      await onSaved(null, `已删除模型卡 ${card.id}`);
    } catch (e) {
      fail(e);
    }
  }

  const loggedIn = auth !== "loading" && !!auth?.loggedIn;
  const rlCount = cardRateLimitCount(form);
  const shownModelRl = form.modelList.filter(
    (m) => rateLimitCount(m.rateLimit) > 0 || modelRlOpen.includes(m.id),
  );
  const unconfiguredModels = form.modelList.filter(
    (m) => !shownModelRl.some((x) => x.id === m.id),
  );
  const followPlaceholder = (v: number | null | undefined) => (v != null ? `跟随卡 (${v})` : "不限");
  const tabs: [ModalTab, string][] = official
    ? [["base", "基础与登录"]]
    : [
        ["base", isApi ? "基础与认证" : "基础与登录"],
        ["models", `模型 (${form.modelList.length})`],
        ["rateLimit", rlCount > 0 ? `限速 (${rlCount})` : "限速"],
      ];
  const activeTab: ModalTab = tabs.some(([id]) => id === tab) ? tab : "base";

  return (
    <ModalDialog label={isNew ? "新建模型卡" : `编辑模型卡 ${form.name || form.id}`} onClose={() => void requestClose()}>
      <form
        className="modal-card"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          save(isApi && key ? key : null);
        }}
      >
        <div className={`mc-head ${tabs.length <= 1 ? "flat" : ""}`}>
          <div className="mc-top">
            <div>
              <h2 className="mc-title">{isNew ? "新建模型卡" : form.name || form.id}</h2>
              {!isNew && <div className="mc-sub">{form.id}</div>}
            </div>
            <button type="button" className="btn-circle" aria-label="关闭" onClick={() => void requestClose()}>
              <CloseIcon />
            </button>
          </div>
          {tabs.length > 1 && (
            <div className="cat-tabs" style={{ paddingBottom: 12 }}>
              {tabs.map(([id, lbl]) => (
                <button
                  key={id}
                  type="button"
                  className={`cat-tab ${activeTab === id ? "on" : ""}`}
                  onClick={() => switchTab(id)}
                >
                  {activeTab === id && (
                    <motion.span className="tab-pill" layoutId="card-modal-tab" transition={TRANSITION_INDICATOR} />
                  )}
                  <span className="tab-lbl">{lbl}</span>
                </button>
              ))}
            </div>
          )}
        </div>

        <div className="mc-body">
          <AnimatePresence mode="wait" initial={false}>
            <motion.div
              key={activeTab}
              className="mc-tab-body"
              variants={tabMotion.subPage}
              custom="inner"
              initial="hidden"
              animate="show"
              exit="exit"
            >
          {activeTab === "base" ? (
            <>
              <motion.div className="field-2" variants={tabMotion.card}>
                {isNew ? (
                  <div className="field">
                    <label>类型</label>
                    <select value={form.kind} onChange={(e) => set("kind", e.target.value as Card["kind"])}>
                      <option value="api">第三方 API</option>
                      <option value="official">Claude 官方</option>
                      <option value="openai_oauth">OpenAI 登录</option>
                      <option value="openai_siwc">ChatGPT (SIWC)</option>
                      <option value="antigravity">Antigravity 登录</option>
                      <option value="ai_studio">AI Studio 网页账户</option>
                    </select>
                  </div>
                ) : (
                  <div className="field">
                    <label>显示名</label>
                    <input
                      value={form.name}
                      placeholder={official ? "Claude Max" : openaiOauth ? "ChatGPT Plus" : openaiSiwc ? "ChatGPT (SIWC)" : antigravity ? "Antigravity" : aiStudio ? "AI Studio" : "DeepSeek"}
                      onChange={(e) => set("name", e.target.value)}
                    />
                  </div>
                )}
                <div className="field">
                  <label>ID</label>
                  <input
                    ref={idInputRef}
                    className="mono"
                    value={form.id}
                    disabled={!isNew}
                    placeholder={official ? "claude-max" : openaiOauth ? "chatgpt-pro" : openaiSiwc ? "chatgpt-siwc" : antigravity ? "antigravity" : aiStudio ? "ai-studio" : "deepseek"}
                    onChange={(e) => set("id", e.target.value.toLowerCase())}
                  />
                </div>
              </motion.div>

              {isNew && (
                <motion.div className="field" variants={tabMotion.card}>
                  <label>显示名</label>
                  <input
                    value={form.name}
                    placeholder={official ? "例如 Claude 备用" : openaiOauth ? "例如 ChatGPT 主号" : openaiSiwc ? "例如 ChatGPT SIWC" : antigravity ? "例如 Antigravity 主号" : aiStudio ? "例如 AI Studio 主号" : "例如 DeepSeek"}
                    onChange={(e) => set("name", e.target.value)}
                  />
                </motion.div>
              )}

              {isApi ? (
                <>
                  <motion.div className="field-2" variants={tabMotion.card}>
                    <div className="field">
                      <label>协议</label>
                      <select
                        value={form.protocol}
                        onChange={(e) => {
                          const next = e.target.value as ApiFormat;
                          setForm((f) => ({ ...f, protocol: next, auth: next === "anthropic" ? f.auth : "bearer" }));
                        }}
                      >
                        <option value="anthropic">{API_FORMAT_LABEL.anthropic}</option>
                        <option value="openai_chat">{API_FORMAT_LABEL.openai_chat}</option>
                        <option value="openai_responses">{API_FORMAT_LABEL.openai_responses}</option>
                        <option value="gemini_native">{API_FORMAT_LABEL.gemini_native}</option>
                      </select>
                    </div>
                    <div className="field">
                      <label>认证</label>
                      <select
                        value={isAnthropic ? form.auth : form.protocol === "gemini_native" ? "x-api-key" : "bearer"}
                        disabled={!isAnthropic}
                        onChange={(e) => set("auth", e.target.value as Card["auth"])}
                      >
                        {isAnthropic ? (
                          <>
                            <option value="bearer">Bearer</option>
                            <option value="x-api-key">x-api-key</option>
                          </>
                        ) : form.protocol === "gemini_native" ? (
                          <option value="x-api-key">x-goog-api-key（固定）</option>
                        ) : (
                          <option value="bearer">Bearer（固定）</option>
                        )}
                      </select>
                    </div>
                  </motion.div>

                  <motion.div className="field" variants={tabMotion.card}>
                    <label htmlFor="card-client-headers">客户端头</label>
                    <select
                      id="card-client-headers"
                      aria-describedby="card-client-headers-hint"
                      value={form.clientHeaderPreset ?? ""}
                      onChange={(e) => set("clientHeaderPreset", (e.target.value || undefined) as Card["clientHeaderPreset"])}
                    >
                      <option value="">保持现状（按协议处理）</option>
                      <option value="claude_code">Claude Code</option>
                      <option value="codex_cli">Codex CLI</option>
                      <option value="gemini_cli">Gemini CLI</option>
                      <option value="minimal">精简（移除客户端标识）</option>
                    </select>
                    <span className="set-sub" id="card-client-headers-hint">
                      仅调整 User-Agent 等客户端标识，适用于拉取模型和新启动的聚合会话。{isAnthropic && "直连不受影响。"}
                    </span>
                  </motion.div>

                  <motion.div className="field" variants={tabMotion.card}>
                    <label>Base URL</label>
                    <input
                      ref={baseUrlInputRef}
                      className="mono"
                      value={form.baseUrl}
                      placeholder={
                        isAnthropic
                          ? "https://api.example.com/anthropic"
                          : form.protocol === "gemini_native"
                            ? "https://generativelanguage.googleapis.com"
                            : "https://api.openai.com/v1"
                      }
                      onChange={(e) => set("baseUrl", e.target.value.trim())}
                    />
                  </motion.div>

                  <motion.div className="field" variants={tabMotion.card}>
                    <div className="field-head">
                      <label htmlFor="card-api-key-input">API Key</label>
                      {hasKey && (
                        <button
                          type="button"
                          className="btn btn-ghost btn-danger btn-sm"
                          style={{ height: 26, padding: "0 10px" }}
                          onClick={clearSavedKey}
                        >
                          清除已保存 Key
                        </button>
                      )}
                    </div>
                    <input
                      id="card-api-key-input"
                      type="password"
                      value={key}
                      placeholder={hasKey ? "••••••••（已保存，留空不改）" : "粘贴 Key"}
                      onChange={(e) => setKey(e.target.value)}
                      autoComplete="off"
                    />
                    <span className="set-sub">
                      存在 Windows 凭据管理器中。{!isAnthropic && "非 Anthropic 协议仅用于聚合模式。"}
                    </span>
                  </motion.div>
                </>
              ) : (
                <motion.div className="set-card" variants={tabMotion.card}>
                  <div className="set-row">
                    {isNew ? (
                      <span className="set-sub">请先保存这张卡，{aiStudio ? "再配置油猴桥接。" : "再进行账号登录。"}</span>
                    ) : (
                      <>
                        <div className="acct-line">
                          {auth === "loading" ? (
                            <span className="set-sub">
                              {openaiOauth && browserWaiting
                                ? "等待浏览器回调 (localhost:1455)…"
                                : openaiSiwc && browserWaiting
                                  ? "等待 ChatGPT (SIWC) 回调 (127.0.0.1)…"
                                  : antigravity && browserWaiting
                                    ? "等待 Google 授权回调…"
                                    : "查询登录状态…"}
                            </span>
                          ) : auth?.loggedIn ? (
                            <span className="acct-email" style={{ fontSize: 13, color: "var(--ink)" }}>
                              {auth.email || auth.orgName || (antigravity ? "Google 账号" : aiStudio ? "AI Studio 账户" : openaiSiwc ? "ChatGPT 账号" : "已登录")}
                              {openaiSiwc && auth.planUsageEnabled !== undefined && (
                                <span
                                  className="set-sub"
                                  style={{
                                    marginLeft: 8,
                                    fontSize: 12,
                                    color: auth.planUsageEnabled ? "var(--success)" : "var(--warning)",
                                  }}
                                >
                                  {auth.planUsageEnabled ? "· 使用 ChatGPT 套餐" : "· 未授权套餐用量"}
                                </span>
                              )}
                              {aiStudio && (() => {
                                const wantEmail = auth.email.trim().toLowerCase();
                                let ready: boolean | undefined = auth.bridgeReady;
                                let connectedNotReady = false;
                                if (aiBridge) {
                                  const matched = aiBridge.clients.filter((c) =>
                                    wantEmail ? c.email.trim().toLowerCase() === wantEmail : true
                                  );
                                  ready = matched.some((c) => c.ready);
                                  connectedNotReady = !ready && matched.length > 0;
                                }
                                if (ready === undefined) return null;
                                return (
                                  <span
                                    className="set-sub"
                                    style={{
                                      marginLeft: 8,
                                      fontSize: 12,
                                      color: ready ? "var(--success)" : "var(--warning)",
                                    }}
                                  >
                                    {ready ? "· 标签页已就绪" : connectedNotReady ? "· 等待 WAA" : "· 标签页未连接"}
                                  </span>
                                );
                              })()}
                            </span>
                          ) : (
                            <span className="set-sub">未登录</span>
                          )}
                        </div>
                        <div style={{ display: "flex", gap: 6, flexShrink: 0, flexWrap: "wrap" }}>
                          {official && !loggedIn && (
                            <button type="button" className="btn btn-primary btn-sm" disabled={auth === "loading"} onClick={login}>
                              登录
                            </button>
                          )}
                          {official && (
                            <button type="button" className="btn btn-sm" disabled={auth === "loading"} onClick={refreshAuth}>
                              刷新
                            </button>
                          )}
                          {openaiOauth && !loggedIn && (
                            <>
                              <button
                                type="button"
                                className="btn btn-primary btn-sm"
                                disabled={browserWaiting || device !== null}
                                onClick={openaiBrowserLogin}
                              >
                                登录
                              </button>
                              <button
                                type="button"
                                className="btn btn-sm"
                                disabled={browserWaiting || device !== null}
                                onClick={openaiDeviceLogin}
                              >
                                设备码
                              </button>
                            </>
                          )}
                          {openaiOauth && browserWaiting && (
                            <button type="button" className="btn btn-sm" onClick={() => void invoke("openai_cancel_login")}>
                              取消
                            </button>
                          )}
                          {openaiSiwc && !loggedIn && (
                            <>
                              <button
                                type="button"
                                className="btn btn-primary btn-sm"
                                disabled={browserWaiting}
                                onClick={() => void openaiSiwcBrowserLogin(false, false)}
                              >
                                {auth && auth !== "loading" && auth.savedClient ? "继续登录" : "使用 ChatGPT 登录"}
                              </button>
                              {auth && auth !== "loading" && auth.savedClient && (
                                <button
                                  type="button"
                                  className="btn btn-sm"
                                  disabled={browserWaiting}
                                  onClick={() => void openaiSiwcBrowserLogin(true, false)}
                                >
                                  切换账号
                                </button>
                              )}
                            </>
                          )}
                          {openaiSiwc && loggedIn && auth.planUsageEnabled === false && (
                            <button
                              type="button"
                              className="btn btn-primary btn-sm"
                              disabled={browserWaiting}
                              onClick={() => void openaiSiwcBrowserLogin(false, true)}
                            >
                              授权套餐
                            </button>
                          )}
                          {openaiSiwc && browserWaiting && (
                            <button type="button" className="btn btn-sm" onClick={() => void invoke("openai_siwc_cancel_login")}>
                              取消
                            </button>
                          )}
                          {antigravity && !loggedIn && (
                            <button
                              type="button"
                              className="btn btn-primary btn-sm"
                              disabled={browserWaiting}
                              onClick={antigravityBrowserLogin}
                            >
                              登录
                            </button>
                          )}
                          {antigravity && browserWaiting && (
                            <button type="button" className="btn btn-sm" onClick={() => void invoke("antigravity_cancel_login")}>
                              取消
                            </button>
                          )}
                          {loggedIn && (
                            <button
                              type="button"
                              className="btn btn-ghost btn-danger btn-sm"
                              disabled={browserWaiting}
                              onClick={logout}
                            >
                              退出
                            </button>
                          )}
                        </div>
                      </>
                    )}
                  </div>

                  {openaiSiwc && !isNew && !loggedIn && (
                    <div className="set-pad">
                      <span className="set-sub">
                        {auth && auth !== "loading" && auth.savedClient
                          ? `已保留上次注册的客户端映射${auth.email ? `（${auth.email}）` : ""}，点「继续登录」可快速续签，或点「切换账号」重新注册其他 ChatGPT 账号/工作区。`
                          : "使用 OpenAI 官方 Sign in with ChatGPT 开源客户端协议动态注册独立 Client ID，经公有 api.openai.com/v1/responses 消耗 ChatGPT Plus/Pro 套餐额度。"}
                      </span>
                    </div>
                  )}

                  {aiStudio && !isNew && (
                    <div className="set-pad">
                      <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 8 }}>
                        <div className="set-title" style={{ margin: 0 }}>
                          浏览器油猴桥接
                          {aiBridge?.running && (
                            <span className="set-sub" style={{ marginLeft: 8, fontWeight: 400 }}>
                              127.0.0.1:{aiBridge.port}
                            </span>
                          )}
                        </div>
                        <div style={{ display: "flex", gap: 6, flexWrap: "wrap" }}>
                          <button type="button" className="btn btn-primary btn-sm" onClick={() => void copyAiUserscript()}>
                            复制油猴脚本
                          </button>
                          <button type="button" className="btn btn-sm" onClick={() => void openAiStudioPage()}>
                            打开 AI Studio
                          </button>
                          <button
                            type="button"
                            className="btn btn-sm"
                            disabled={aiBridgeLoading}
                            onClick={() => void refreshAiBridge()}
                          >
                            {aiBridgeLoading ? "检测中…" : "刷新"}
                          </button>
                        </div>
                      </div>

                      {aiBridge && aiBridge.clients.length > 0 ? (
                        <div style={{ display: "flex", flexDirection: "column", gap: 6 }}>
                          <span className="set-sub" style={{ color: "var(--ink)" }}>
                            已连接的 AI Studio 标签页（点击绑定到此卡）
                          </span>
                          {aiBridge.clients.map((c) => {
                            const bound = Boolean(
                              auth && auth !== "loading" && auth.loggedIn && c.email && auth.email.toLowerCase() === c.email.toLowerCase()
                            );
                            return (
                              <button
                                key={c.clientId}
                                type="button"
                                className="choice-tile"
                                disabled={aiBinding}
                                style={{ height: "auto", minHeight: 40, justifyContent: "space-between", padding: "8px 10px" }}
                                onClick={() => void bindAiClient(c)}
                              >
                                <span style={{ display: "flex", flexDirection: "column", alignItems: "flex-start", gap: 2 }}>
                                  <span className="c-name">
                                    {c.email || "未识别邮箱的 AI Studio 标签页"}
                                    {bound ? " · 当前绑定" : ""}
                                  </span>
                                  <span className="set-sub" style={{ fontSize: 11 }}>
                                    /u/{c.authUser}
                                    {c.tier ? ` · ${c.tier}` : ""}
                                    {c.ready ? " · WAA 已就绪" : " · 等待 WAA（请刷新 AI Studio 聊天页）"}
                                  </span>
                                </span>
                                <span className="set-sub" style={{ fontSize: 11 }}>
                                  {bound ? "已绑定" : "绑定"}
                                </span>
                              </button>
                            );
                          })}
                        </div>
                      ) : (
                        <span className="set-sub">
                          尚未检测到已连接的浏览器标签页。点「复制油猴脚本」安装到 Tampermonkey / Violentmonkey，然后打开或刷新 AI Studio 聊天页即可自动连上。
                        </span>
                      )}

                      <span className="set-sub">
                        请求直接经本机真实 Chrome 会话发出并调用官网 WAA，不保存 Cookie、无需第三方可执行程序。使用时保持一个 AI Studio 聊天页开启，建议在 Chrome「内存节省程序」中将 aistudio.google.com 设为始终保持活跃。
                      </span>
                    </div>
                  )}

                  <CollapseBox open={!isNew && !!device}>
                    {!isNew && device && (
                      <div className="set-pad">
                        <div className="device-box">
                          <div className="set-title">
                            设备码：<span className="mono">{device.userCode}</span>
                          </div>
                          <div style={{ display: "flex", gap: 8, flexWrap: "wrap" }}>
                            <button
                              type="button"
                              className="btn btn-primary btn-sm"
                              onClick={() => void invoke("open_url", { url: device.verificationUri })}
                            >
                              打开验证页面
                            </button>
                            <button
                              type="button"
                              className="btn btn-sm"
                              onClick={() => {
                                navigator.clipboard?.writeText(device.userCode);
                                setMsg({ text: `已复制设备码 ${device.userCode}` });
                              }}
                            >
                              复制设备码
                            </button>
                            <button type="button" className="btn btn-ghost btn-sm" onClick={() => setDevice(null)}>
                              取消
                            </button>
                          </div>
                        </div>
                      </div>
                    )}
                  </CollapseBox>

                  {!isNew && isLoginCard && loggedIn && (
                    <div className="set-pad">
                      <UsagePanel
                        card={form.id}
                        kind={form.kind}
                        initialUsage={cachedUsage}
                        onUpdated={(u) => onUsageUpdated?.(form.id, u)}
                      />
                    </div>
                  )}
                </motion.div>
              )}

              {!official && (
                <motion.div className="set-card" variants={tabMotion.card}>
                  <SettingRow
                    title="完整响应后转发（失败自动重试）"
                    control={
                      <ToggleSwitch
                        checked={form.bufferedResponses ?? false}
                        onChange={(v) => set("bufferedResponses", v || undefined)}
                        label="完整响应后转发（失败自动重试）"
                      />
                    }
                  >
                    <span className="set-sub">
                      仅对聚合模式生效，直连不受影响。流式请求收到完整响应后才显示内容，不再逐字输出。重试可能额外计费。保存后请重启会话。
                    </span>
                  </SettingRow>
                </motion.div>
              )}

              {!isNew && (
                <motion.span className="set-sub" variants={tabMotion.card}>
                  {users.length ? `正在使用的环境：${users.join("、")}` : "当前没有环境使用这张卡"}
                </motion.span>
              )}
            </>
          ) : activeTab === "models" ? (
            <>
              <motion.div
                style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 12 }}
                variants={tabMotion.card}
              >
                <span style={{ fontWeight: 500, color: "var(--ink)" }}>模型清单</span>
                <button
                  type="button"
                  className="btn btn-sm"
                  disabled={fetching || (isApi ? !form.baseUrl : isNew || !loggedIn)}
                  onClick={fetchModels}
                >
                  {fetching ? "正在拉取…" : "从上游拉取"}
                </button>
              </motion.div>

              <motion.div className="set-card" variants={tabMotion.card}>
                <div className="set-pad" style={{ paddingTop: 6, paddingBottom: 6 }}>
                  {form.modelList.length === 0 ? (
                    <div className="set-sub" style={{ padding: "10px 0" }}>
                      还没有模型。点右上角「从上游拉取」，或在下方手动添加。
                    </div>
                  ) : (
                    form.modelList.map((m) => (
                      <div key={m.id} className={openaiOauth ? "m-row codex-row" : "m-row"}>
                        <span className="m-id" title={m.id}>
                          {m.id}
                        </span>
                        {openaiOauth && fastButton(m.id)}
                        <input
                          type="number"
                          className="ctx-input"
                          min={1}
                          value={m.context}
                          onChange={(e) => setContext(m.id, Number(e.target.value) || DEFAULT_CONTEXT)}
                          title="上下文窗口（token）"
                        />
                        <button
                          type="button"
                          className={`ctx-btn ${m.context === DEFAULT_CONTEXT ? "active" : ""}`}
                          onClick={() => setContext(m.id, DEFAULT_CONTEXT)}
                        >
                          200K
                        </button>
                        <button
                          type="button"
                          className={`ctx-btn ${m.context >= CONTEXT_1M ? "active" : ""}`}
                          onClick={() => setContext(m.id, CONTEXT_1M)}
                        >
                          1M
                        </button>
                        <button
                          type="button"
                          className="btn btn-ghost btn-danger btn-icon-sm"
                          aria-label={`移除模型 ${m.id}`}
                          title="移除模型"
                          onClick={() => removeModel(m.id)}
                        >
                          <CloseIcon className="ui-icon" />
                        </button>
                      </div>
                    ))
                  )}
                </div>
              </motion.div>

              {openaiOauth && (
                <motion.div className="set-sub" variants={tabMotion.card}>
                  点击模型旁的 Fast 开启加速，可能增加额度消耗。拉取后显示上游标注的倍率，保存后在新会话中生效。
                </motion.div>
              )}

              <motion.div style={{ display: "flex", gap: 8 }} variants={tabMotion.card}>
                <input
                  className="manual-model-input"
                  value={manual}
                  onChange={(e) => setManual(e.target.value.trim())}
                  onKeyDown={(e) => {
                    if (e.key === "Enter") {
                      e.preventDefault();
                      if (manual) addModel(manual);
                      setManual("");
                    }
                  }}
                  placeholder="手动输入模型 ID"
                />
                <button
                  type="button"
                  className="btn btn-sm"
                  disabled={!manual}
                  onClick={() => {
                    addModel(manual);
                    setManual("");
                  }}
                >
                  添加
                </button>
              </motion.div>

              {fetched.length > 0 && (
                <motion.div className="fetched-box" variants={tabMotion.card}>
                  {fetched.map((id) => {
                    const checked = inList(id);
                    return (
                      <button
                        key={id}
                        type="button"
                        className={`choice-tile ${checked ? "on" : ""}`}
                        style={{ height: 34, fontSize: 12.5 }}
                        onClick={() => (checked ? removeModel(id) : addModel(id))}
                      >
                        <span className="c-box">
                          <CheckIcon />
                        </span>
                        <span className="c-name mono">{id}</span>
                        {openaiOauth && fastTiers.has(id) && (
                          <span className="fast-info">{fastLabel(fastTiers.get(id))}</span>
                        )}
                      </button>
                    );
                  })}
                </motion.div>
              )}

              <motion.span className="set-sub" variants={tabMotion.card}>
                窗口默认 200K；聚合模式下 ≥ 1M 的模型会自动附带 <span className="mono">[1m]</span> 后缀。
              </motion.span>
            </>
          ) : (
            <>
              <motion.div
                style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 12 }}
                variants={tabMotion.card}
              >
                <span style={{ fontWeight: 500, color: "var(--ink)" }}>模型卡默认限速</span>
                {(rlCount > 0 || modelRlOpen.length > 0) && (
                  <button type="button" className="btn btn-ghost btn-sm" onClick={clearRateLimit}>
                    清空全部
                  </button>
                )}
              </motion.div>

              <motion.div className="field-2" variants={tabMotion.card}>
                <div className="field">
                  <label htmlFor="card-rl-rpm">每分钟请求数（RPM）</label>
                  <input
                    id="card-rl-rpm"
                    type="number"
                    className="mono"
                    min={1}
                    step={1}
                    value={form.rateLimit?.rpm ?? ""}
                    placeholder="不限"
                    onChange={(e) => setRateLimitField("rpm", e.target.value)}
                  />
                  <span className="set-sub">60 秒滑动窗口内允许发起的最大请求数</span>
                </div>
                <div className="field">
                  <label htmlFor="card-rl-interval">最小请求间隔（ms）</label>
                  <input
                    id="card-rl-interval"
                    type="number"
                    className="mono"
                    min={1}
                    step={100}
                    value={form.rateLimit?.minIntervalMs ?? ""}
                    placeholder="不限"
                    onChange={(e) => setRateLimitField("minIntervalMs", e.target.value)}
                  />
                  <span className="set-sub">相邻两次请求发起的最小间隔，如 1000 = 1 秒</span>
                </div>
              </motion.div>

              <motion.div className="field-2" variants={tabMotion.card}>
                <div className="field">
                  <label htmlFor="card-rl-conc">最大并发数</label>
                  <input
                    id="card-rl-conc"
                    type="number"
                    className="mono"
                    min={1}
                    step={1}
                    value={form.rateLimit?.maxConcurrency ?? ""}
                    placeholder="不限"
                    onChange={(e) => setRateLimitField("maxConcurrency", e.target.value)}
                  />
                  <span className="set-sub">同时在途的上游请求上限（含流式生成过程）</span>
                </div>
                <div className="field">
                  <label htmlFor="card-rl-tpm">每分钟 Token 数（TPM）</label>
                  <input
                    id="card-rl-tpm"
                    type="number"
                    className="mono"
                    min={1}
                    step={1000}
                    value={form.rateLimit?.tpm ?? ""}
                    placeholder="不限"
                    onChange={(e) => setRateLimitField("tpm", e.target.value)}
                  />
                  <span className="set-sub">发送前按输入估算，响应完成后用实际用量结算</span>
                </div>
              </motion.div>

              <motion.div
                style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 12, marginTop: 4 }}
                variants={tabMotion.card}
              >
                <span style={{ fontWeight: 500, color: "var(--ink)" }}>按模型单独覆写</span>
                {unconfiguredModels.length > 0 && (
                  <select
                    aria-label="添加模型限速覆写"
                    value=""
                    style={{ width: "auto", maxWidth: 240, height: 30, fontSize: 12.5 }}
                    onChange={(e) => {
                      const id = e.target.value;
                      if (id) setModelRlOpen((prev) => (prev.includes(id) ? prev : [...prev, id]));
                    }}
                  >
                    <option value="">+ 选择模型添加覆写…</option>
                    {unconfiguredModels.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.id}
                      </option>
                    ))}
                  </select>
                )}
              </motion.div>

              {form.modelList.length === 0 ? (
                <motion.span className="set-sub" variants={tabMotion.card}>
                  请先在「模型」标签页添加模型，即可按模型代号分别设置独立的 TPM / RPM / 并发 / 间隔。
                </motion.span>
              ) : shownModelRl.length === 0 ? (
                <motion.span className="set-sub" variants={tabMotion.card}>
                  尚未设置模型级覆写；所有模型共用上方默认限速。已填写的维度将按模型代号独立计数并覆盖卡级同名维度，留空维度仍跟随卡级。
                </motion.span>
              ) : (
                shownModelRl.map((m) => (
                  <motion.div key={m.id} className="set-card" variants={tabMotion.card}>
                    <div className="set-pad" style={{ display: "flex", flexDirection: "column", gap: 10 }}>
                      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center", gap: 8 }}>
                        <span className="mono" style={{ fontSize: 12.5, fontWeight: 500, color: "var(--ink)", wordBreak: "break-all" }}>
                          {m.id}
                        </span>
                        <button
                          type="button"
                          className="btn btn-ghost btn-danger btn-sm"
                          style={{ height: 24, padding: "0 8px", flexShrink: 0 }}
                          onClick={() => removeModelRateLimit(m.id)}
                        >
                          移除
                        </button>
                      </div>
                      <div className="field-2">
                        <div className="field">
                          <label>RPM</label>
                          <input
                            type="number"
                            className="mono"
                            min={1}
                            step={1}
                            value={m.rateLimit?.rpm ?? ""}
                            placeholder={followPlaceholder(form.rateLimit?.rpm)}
                            onChange={(e) => setModelRateLimitField(m.id, "rpm", e.target.value)}
                          />
                        </div>
                        <div className="field">
                          <label>最小间隔（ms）</label>
                          <input
                            type="number"
                            className="mono"
                            min={1}
                            step={100}
                            value={m.rateLimit?.minIntervalMs ?? ""}
                            placeholder={followPlaceholder(form.rateLimit?.minIntervalMs)}
                            onChange={(e) => setModelRateLimitField(m.id, "minIntervalMs", e.target.value)}
                          />
                        </div>
                      </div>
                      <div className="field-2">
                        <div className="field">
                          <label>最大并发数</label>
                          <input
                            type="number"
                            className="mono"
                            min={1}
                            step={1}
                            value={m.rateLimit?.maxConcurrency ?? ""}
                            placeholder={followPlaceholder(form.rateLimit?.maxConcurrency)}
                            onChange={(e) => setModelRateLimitField(m.id, "maxConcurrency", e.target.value)}
                          />
                        </div>
                        <div className="field">
                          <label>TPM</label>
                          <input
                            type="number"
                            className="mono"
                            min={1}
                            step={1000}
                            value={m.rateLimit?.tpm ?? ""}
                            placeholder={followPlaceholder(form.rateLimit?.tpm)}
                            onChange={(e) => setModelRateLimitField(m.id, "tpm", e.target.value)}
                          />
                        </div>
                      </div>
                    </div>
                  </motion.div>
                ))
              )}

              <motion.span className="set-sub" variants={tabMotion.card}>
                仅在聚合模式经本地网关转发时生效（单会话进程内），保存后实时同步到运行中的网关会话，无需重启。模型级填写的维度按该模型独立计数并覆盖卡级同名维度（可放宽也可收紧），留空维度沿用卡级共享限速。超限时按队列平滑等待，客户端取消自动释放槽位。
              </motion.span>
            </>
          )}
            </motion.div>
          </AnimatePresence>

          <MsgLine msg={msg} />
        </div>

        <div className="mc-foot">
          {!isNew ? (
            <button type="button" className="btn btn-ghost btn-danger btn-sm" onClick={remove}>
              删除
            </button>
          ) : (
            <span />
          )}
          <div style={{ display: "flex", gap: 8 }}>
            <button type="button" className="btn btn-sm" onClick={() => void requestClose()}>
              取消
            </button>
            <button type="submit" className="btn btn-primary btn-sm">
              保存
            </button>
          </div>
        </div>
      </form>
    </ModalDialog>
  );
}
