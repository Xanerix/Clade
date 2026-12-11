// ==UserScript==
// @name         Clade AI Studio Bridge
// @namespace    https://clade.local/
// @version      0.1.0
// @description  通过本机 Clade 网关桥接 Google AI Studio Playground（零第三方二进制、使用真实浏览器会话与 WAA）
// @match        https://aistudio.google.com/*
// @run-at       document-start
// @grant        GM_xmlhttpRequest
// @grant        unsafeWindow
// @connect      127.0.0.1
// @connect      localhost
// ==/UserScript==

(function () {
  "use strict";

  const PAGE = typeof unsafeWindow !== "undefined" ? unsafeWindow : window;
  if (PAGE !== PAGE.top || location.origin !== "https://aistudio.google.com") {
    return;
  }

  const BRIDGE_URL = "http://127.0.0.1:{{PORT}}";
  const BRIDGE_TOKEN = "{{TOKEN}}";
  const MAKERSUITE_HOST = "alkalimakersuite-pa.clients6.google.com";
  const LIST_MODELS_URL =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/ListModels";
  const BENEFIT_TIER_URL =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/GetAiStudioBenefitTier";

  function getOrCreateClientId() {
    const key = "__clade_aistudio_client_id__";
    try {
      const existing = sessionStorage.getItem(key);
      if (existing) return existing;
    } catch {}
    const fresh =
      "tab-" +
      (typeof crypto !== "undefined" && crypto.randomUUID
        ? crypto.randomUUID()
        : Math.random().toString(36).slice(2) + Date.now().toString(36));
    try {
      sessionStorage.setItem(key, fresh);
    } catch {}
    return fresh;
  }

  const clientId = getOrCreateClientId();

  const state = {
    connected: false,
    busy: false,
    lastError: "",
    waaService: null,
    snapshotFn: null,
    apiKey: "",
    authUser: detectAuthUser(),
    visitId: "",
    loggingBin: "",
    g1TierHeader: "",
    email: "",
    tier: "",
    activeXhrs: new Map(),
  };

  function detectAuthUser() {
    const m = location.pathname.match(/^\/u\/(\d+)\//);
    return m ? Math.min(9, parseInt(m[1], 10) || 0) : 0;
  }

  // ---------- 1. document-start 捕获官方 WAA service 与 snapshot ----------

  function scanMakerSuiteNamespace(ns) {
    if (!ns || (typeof ns !== "object" && typeof ns !== "function")) return;

    // 定位高层 snapshot(service, digest)
    if (!state.snapshotFn) {
      for (const key of Object.keys(ns)) {
        try {
          const fn = ns[key];
          if (typeof fn !== "function") continue;
          const src = Function.prototype.toString.call(fn);
          if (src.includes(".snapshot({") && src.includes("content") && src.includes("yield")) {
            state.snapshotFn = fn;
            break;
          }
        } catch {}
      }
    }

    // 拦截 WAA service 原型的 getMetadata 以捕获首个运行实例
    if (!state.waaService) {
      for (const key of Object.keys(ns)) {
        try {
          const ctor = ns[key];
          if (typeof ctor !== "function" || !ctor.prototype) continue;
          const proto = ctor.prototype;
          if (typeof proto.initialize !== "function") continue;
          const desc = Object.getOwnPropertyDescriptor(proto, "getMetadata");
          const original = desc && desc.value;
          if (typeof original !== "function") continue;
          if (!Function.prototype.toString.call(original).includes("X-Goog-Api-Key")) continue;
          if (proto.__cladeHooked) break;
          proto.__cladeHooked = true;
          proto.getMetadata = function () {
            if (!state.waaService) {
              state.waaService = this;
              proto.getMetadata = original;
              updateBadge();
              notifyStateChanged();
            }
            return original.apply(this, arguments);
          };
          break;
        } catch {}
      }
    }
  }

  function installMakerSuiteTrap() {
    if (PAGE.default_MakerSuite) {
      scanMakerSuiteNamespace(PAGE.default_MakerSuite);
      return;
    }
    try {
      let current = undefined;
      Object.defineProperty(PAGE, "default_MakerSuite", {
        configurable: true,
        enumerable: false,
        get() {
          return current;
        },
        set(ns) {
          current = ns;
          try {
            delete PAGE.default_MakerSuite;
            PAGE.default_MakerSuite = ns;
          } catch {}
          queueMicrotask(() => {
            scanMakerSuiteNamespace(ns);
            updateBadge();
          });
        },
      });
    } catch {}
  }

  // ---------- 2. 被动嗅探页面自身发往 MakerSuite 的公共协议头 ----------

  const NativeXHR = PAGE.XMLHttpRequest;
  const origOpen = NativeXHR.prototype.open;
  const origSetHeader = NativeXHR.prototype.setRequestHeader;

  NativeXHR.prototype.open = function (method, url) {
    try {
      this.__cladeUrl = typeof url === "string" ? url : String(url || "");
    } catch {}
    return origOpen.apply(this, arguments);
  };

  NativeXHR.prototype.setRequestHeader = function (name, value) {
    try {
      if (this.__cladeUrl && this.__cladeUrl.includes(MAKERSUITE_HOST)) {
        const lower = String(name || "").toLowerCase();
        const val = String(value || "").trim();
        if (val) {
          if (lower === "x-goog-api-key") {
            const changed = state.apiKey !== val;
            state.apiKey = val;
            if (changed) notifyStateChanged();
          } else if (lower === "x-goog-authuser") state.authUser = parseInt(val, 10) || 0;
          else if (lower === "x-aistudio-visit-id") state.visitId = val;
          else if (lower === "x-goog-ext-519733851-bin") state.loggingBin = val;
          else if (lower === "x-aistudio-g1-tier") state.g1TierHeader = val;
        }
      }
    } catch {}
    return origSetHeader.apply(this, arguments);
  };

  installMakerSuiteTrap();

  // ---------- 3. 公共协议头与 SAPISIDHASH 计算 ----------

  function extractApiKeyFromDOM() {
    if (state.apiKey) return state.apiKey;
    try {
      const html = document.documentElement ? document.documentElement.innerHTML : "";
      const m = html.match(/"WIu0Nc"\s*:\s*"([^"]+)"/);
      if (m && m[1]) {
        state.apiKey = m[1];
      }
    } catch {}
    return state.apiKey;
  }

  function ensureVisitId() {
    if (!state.visitId) {
      const id =
        typeof crypto !== "undefined" && crypto.randomUUID
          ? crypto.randomUUID()
          : "00000000-0000-4000-8000-000000000000";
      state.visitId = "v1_" + btoa(id);
    }
    return state.visitId;
  }

  function readCookie(name) {
    const raw = document.cookie || "";
    const parts = raw.split(";");
    for (const p of parts) {
      const idx = p.indexOf("=");
      if (idx === -1) continue;
      if (p.slice(0, idx).trim() === name) {
        return p.slice(idx + 1).trim();
      }
    }
    return "";
  }

  async function sha1Hex(text) {
    const data = new TextEncoder().encode(text);
    const buf = await crypto.subtle.digest("SHA-1", data);
    return Array.from(new Uint8Array(buf))
      .map((b) => b.toString(16).padStart(2, "0"))
      .join("");
  }

  async function buildSapisidAuth() {
    const ts = Math.floor(Date.now() / 1000);
    const origin = "https://aistudio.google.com";
    const defs = [
      ["SAPISIDHASH", "SAPISID"],
      ["SAPISID1PHASH", "__Secure-1PAPISID"],
      ["SAPISID3PHASH", "__Secure-3PAPISID"],
    ];
    const out = [];
    for (const [label, cookieName] of defs) {
      const val = readCookie(cookieName);
      if (!val) continue;
      const hash = await sha1Hex(`${ts} ${val} ${origin}`);
      out.push(`${label} ${ts}_${hash}`);
    }
    if (out.length === 0) {
      throw new Error("未找到 Google 登录 Cookie（SAPISID），请确认已在当前标签页登录 AI Studio");
    }
    return out.join(" ");
  }

  function detectEmailFromDOM() {
    if (state.email) return state.email;
    try {
      const texts = [];
      for (const el of document.querySelectorAll("[aria-label]")) {
        const v = el.getAttribute("aria-label");
        if (v && v.includes("@")) texts.push(v);
      }
      if (document.body && document.body.innerText) {
        texts.push(document.body.innerText.slice(0, 8000));
      }
      const m = texts.join("\n").match(/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i);
      if (m && m[0]) {
        state.email = m[0];
      }
    } catch {}
    return state.email;
  }

  async function buildRpcHeaders(g1TierOverride) {
    const apiKey = extractApiKeyFromDOM();
    if (!apiKey) {
      throw new Error("未捕获到 X-Goog-Api-Key，请刷新 AI Studio 页面后再试");
    }
    const auth = await buildSapisidAuth();
    const headers = [];
    const tierHdr = g1TierOverride || state.g1TierHeader;
    if (tierHdr) headers.push(["X-AIStudio-G1-Tier", tierHdr]);
    headers.push(["X-AIStudio-Visit-Id", ensureVisitId()]);
    if (state.loggingBin) headers.push(["X-Goog-Ext-519733851-bin", state.loggingBin]);
    headers.push(["X-Goog-Api-Key", apiKey]);
    headers.push(["X-Goog-AuthUser", String(state.authUser)]);
    headers.push(["Authorization", auth]);
    headers.push(["Content-Type", "application/json+protobuf"]);
    headers.push(["X-User-Agent", "grpc-web-javascript/0.1"]);
    return headers;
  }

  // ---------- 4. WAA proof 生成 ----------

  function findVisibleTextarea() {
    try {
      const nodes = [...document.querySelectorAll("ms-prompt-box textarea")].filter((el) => {
        if (typeof el.checkVisibility === "function") {
          return el.checkVisibility({ visibilityProperty: true });
        }
        return el.offsetParent !== null;
      });
      return nodes.length === 1 ? nodes[0] : null;
    } catch {
      return null;
    }
  }

  async function computeWaaProof(promptText, digest) {
    if (!state.snapshotFn && PAGE.default_MakerSuite) {
      scanMakerSuiteNamespace(PAGE.default_MakerSuite);
    }
    if (!state.waaService || !state.snapshotFn) {
      throw new Error(
        "官方 WAA service 尚未捕获，请在打开的 AI Studio 聊天页刷新一次页面（Ctrl+R）后再试"
      );
    }

    const normalized = String(promptText || "").replace(/\r\n?/g, "\n");
    const textarea = findVisibleTextarea();
    const setter = textarea
      ? Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set
      : null;
    const prevValue = textarea ? textarea.value : "";

    try {
      if (textarea && setter && textarea.value !== normalized) {
        setter.call(textarea, normalized);
      }
      const proof = await state.snapshotFn.call(PAGE.default_MakerSuite, state.waaService, digest);
      if (typeof proof !== "string" || !proof.startsWith("!")) {
        throw new Error("WAA snapshot 返回的 proof 无效，请确认当前停留在 AI Studio 聊天页并刷新重试");
      }
      return proof;
    } finally {
      if (textarea && setter && textarea.value !== prevValue) {
        setter.call(textarea, prevValue);
      }
    }
  }

  // ---------- 5. 本机 Bridge HTTP 通信（GM_xmlhttpRequest，穿透 CSP） ----------

  function bridgeRequest(method, path, body, timeoutMs = 20000) {
    return new Promise((resolve, reject) => {
      if (typeof GM_xmlhttpRequest !== "function") {
        reject(new Error("当前油猴环境缺少 GM_xmlhttpRequest 权限"));
        return;
      }
      let settled = false;
      const done = (fn, val) => {
        if (settled) return;
        settled = true;
        clearTimeout(guardTimer);
        fn(val);
      };
      const guardTimer = setTimeout(() => {
        done(reject, new Error("连接本机 Clade Bridge 超时"));
      }, timeoutMs + 3000);
      try {
        GM_xmlhttpRequest({
          method,
          url: BRIDGE_URL + path,
          anonymous: true,
          headers: {
            "X-Clade-Token": BRIDGE_TOKEN,
            ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
          },
          data: body !== undefined ? JSON.stringify(body) : undefined,
          timeout: timeoutMs,
          onload(resp) {
            done(resolve, resp);
          },
          onerror(err) {
            const detail = err && err.error ? String(err.error) : "无法连接到本机 Clade Bridge";
            done(reject, new Error(detail));
          },
          onabort() {
            done(reject, new Error("请求本机 Clade Bridge 被中止"));
          },
          ontimeout() {
            done(reject, new Error("连接本机 Clade Bridge 超时"));
          },
        });
      } catch (e) {
        done(reject, new Error(String(e && e.message ? e.message : e)));
      }
    });
  }

  let lastRegFingerprint = "";
  let regInFlight = false;

  function regFingerprint(payload) {
    return JSON.stringify([
      payload.email,
      payload.authUser,
      payload.tier,
      payload.hasApiKey,
      payload.hasWaa,
      payload.ready,
    ]);
  }

  function currentRegPayload() {
    state.authUser = detectAuthUser();
    detectEmailFromDOM();
    extractApiKeyFromDOM();
    if (!state.snapshotFn && PAGE.default_MakerSuite) {
      scanMakerSuiteNamespace(PAGE.default_MakerSuite);
    }
    return {
      clientId,
      email: state.email,
      authUser: state.authUser,
      tier: state.tier,
      hasApiKey: Boolean(state.apiKey),
      hasWaa: Boolean(state.waaService && state.snapshotFn),
      ready: Boolean(state.apiKey && state.waaService && state.snapshotFn),
      pageUrl: location.href,
    };
  }

  async function registerClient() {
    const payload = currentRegPayload();
    const fp = regFingerprint(payload);
    const resp = await bridgeRequest("POST", "/bridge/register", payload, 5000);
    if (resp.status !== 200) {
      throw new Error(`注册失败 HTTP ${resp.status}`);
    }
    lastRegFingerprint = fp;
  }

  // 当邮箱 / API Key / WAA 就绪状态在长轮询期间发生变化时，立刻补发一次 register；
  // 只有服务端返回 200 后才推进指纹，避免竞态或瞬时失败导致错过同步。
  function notifyStateChanged() {
    if (regInFlight) return;
    const payload = currentRegPayload();
    const fp = regFingerprint(payload);
    if (fp === lastRegFingerprint) return;
    regInFlight = true;
    bridgeRequest("POST", "/bridge/register", payload, 5000)
      .then((resp) => {
        if (resp.status === 200) {
          lastRegFingerprint = fp;
          if (!state.connected) {
            state.connected = true;
            state.lastError = "";
            updateBadge();
          }
        }
      })
      .catch(() => {})
      .finally(() => {
        regInFlight = false;
      });
  }

  // 严格按序发送 task 事件，收到 cancel=true 立即中止 XHR
  function createTaskPusher(taskId) {
    let seq = 0;
    let chain = Promise.resolve();
    let cancelled = false;

    const push = (event) => {
      if (cancelled && event.kind !== "done" && event.kind !== "error") {
        return chain;
      }
      const mySeq = seq++;
      chain = chain
        .then(async () => {
          const resp = await bridgeRequest(
            "POST",
            `/bridge/task/${encodeURIComponent(taskId)}/event`,
            { seq: mySeq, ...event },
            15000
          );
          if (resp.status === 200 && resp.responseText) {
            try {
              const data = JSON.parse(resp.responseText);
              if (data && data.cancel) {
                cancelled = true;
                const xhr = state.activeXhrs.get(taskId);
                if (xhr) xhr.abort();
              }
            } catch {}
          }
        })
        .catch(() => {});
      return chain;
    };

    return {
      push,
      flush: () => chain,
      isCancelled: () => cancelled,
    };
  }

  // ---------- 6. 执行任务：list_models / generate ----------

  function pageRpcPost(url, headers, body) {
    return new Promise((resolve, reject) => {
      const xhr = new NativeXHR();
      origOpen.call(xhr, "POST", url, true);
      xhr.withCredentials = true;
      for (const [k, v] of headers) {
        origSetHeader.call(xhr, k, v);
      }
      xhr.onload = () => resolve({ status: xhr.status, text: xhr.responseText || "" });
      xhr.onerror = () => reject(new Error("浏览器网络请求失败"));
      xhr.send(body);
    });
  }

  async function handleListModels(task) {
    const pusher = createTaskPusher(task.taskId);
    try {
      const headers = await buildRpcHeaders("");
      const [modelsResp, tierResp] = await Promise.all([
        pageRpcPost(LIST_MODELS_URL, headers, "[]"),
        pageRpcPost(BENEFIT_TIER_URL, headers, "[]").catch(() => ({ status: 0, text: "" })),
      ]);
      if (tierResp.status === 200 && tierResp.text) {
        const m = tierResp.text.match(/^\[\s*(\d+)/);
        const code = m ? parseInt(m[1], 10) : 0;
        const map = { 0: "Free", 1: "Pro", 2: "Ultra", 3: "Plus" };
        state.tier = map[code] || "Free";
        if (code === 1) state.g1TierHeader = "TIER1";
        else if (code === 2) state.g1TierHeader = "TIER2";
        else state.g1TierHeader = "";
      }
      await pusher.push({
        kind: "done",
        status: modelsResp.status,
        text: JSON.stringify({
          modelsRaw: modelsResp.text,
          tierRaw: tierResp.text,
          email: detectEmailFromDOM(),
          authUser: state.authUser,
        }),
      });
    } catch (e) {
      await pusher.push({ kind: "error", error: String(e && e.message ? e.message : e) });
    } finally {
      await pusher.flush();
    }
  }

  async function handleGenerate(task) {
    const pusher = createTaskPusher(task.taskId);
    state.busy = true;
    updateBadge();
    try {
      const proof = await computeWaaProof(task.prompt || "", task.digest || "");
      const body = String(task.bodyPrefix || "") + JSON.stringify(proof) + String(task.bodySuffix || "");
      const headers = await buildRpcHeaders(task.g1TierHeader || "");

      await new Promise((resolve) => {
        const xhr = new NativeXHR();
        state.activeXhrs.set(task.taskId, xhr);
        let headSent = false;
        let sentLen = 0;
        let finished = false;

        const finish = (finalEvent) => {
          if (finished) return;
          finished = true;
          state.activeXhrs.delete(task.taskId);
          pusher.push(finalEvent);
          pusher.flush().finally(resolve);
        };

        const flushDelta = () => {
          if (finished || pusher.isCancelled()) return;
          if (!headSent && xhr.readyState >= 2) {
            headSent = true;
            pusher.push({ kind: "head", status: xhr.status || 0 });
          }
          const text = xhr.responseText || "";
          if (text.length > sentLen) {
            const delta = text.slice(sentLen);
            sentLen = text.length;
            pusher.push({ kind: "chunk", text: delta });
          }
        };

        origOpen.call(xhr, "POST", task.url, true);
        xhr.withCredentials = true;
        for (const [k, v] of headers) {
          origSetHeader.call(xhr, k, v);
        }
        xhr.onreadystatechange = flushDelta;
        xhr.onprogress = flushDelta;
        xhr.onload = () => {
          flushDelta();
          finish({ kind: "done", status: xhr.status || 200 });
        };
        xhr.onerror = () => {
          finish({ kind: "error", error: "浏览器向 AI Studio 发起请求失败（网络或会话中断）" });
        };
        xhr.onabort = () => {
          finish({ kind: "done", status: 499 });
        };
        xhr.send(body);
      });
    } catch (e) {
      await pusher.push({ kind: "error", error: String(e && e.message ? e.message : e) });
      await pusher.flush();
    } finally {
      state.busy = false;
      updateBadge();
    }
  }

  async function dispatchTask(task) {
    if (!task || !task.taskId) return;
    if (task.kind === "list_models") {
      await handleListModels(task);
    } else if (task.kind === "generate") {
      await handleGenerate(task);
    }
  }

  // ---------- 7. 主循环：心跳 + 长轮询 ----------

  function sleep(ms) {
    return new Promise((r) => setTimeout(r, ms));
  }

  async function pollLoop() {
    let backoff = 1500;
    while (true) {
      try {
        await registerClient();
        if (!state.connected) {
          state.connected = true;
          state.lastError = "";
          backoff = 1500;
          updateBadge();
        }
        const resp = await bridgeRequest(
          "GET",
          `/bridge/poll?client_id=${encodeURIComponent(clientId)}`,
          undefined,
          32000
        );
        if (resp.status === 200 && resp.responseText) {
          let task = null;
          try {
            task = JSON.parse(resp.responseText);
          } catch {}
          if (task && task.taskId) {
            await dispatchTask(task);
          }
        } else if (resp.status !== 204) {
          throw new Error(`轮询异常 HTTP ${resp.status}`);
        }
      } catch (e) {
        if (state.connected) {
          state.connected = false;
        }
        state.lastError = String(e && e.message ? e.message : e);
        updateBadge();
        await sleep(backoff);
        backoff = Math.min(5000, backoff + 1000);
      }
    }
  }

  // ---------- 8. 页面角落极简状态浮标（纯 DOM API，兼容 Google Trusted Types CSP） ----------

  let badgeEl = null;
  let badgeDotEl = null;
  let badgeLabelEl = null;

  function ensureBadge() {
    if (badgeEl) return badgeEl;
    if (!document.body) return null;
    const el = document.createElement("div");
    el.id = "clade-aistudio-bridge-badge";
    el.style.cssText = [
      "position:fixed",
      "right:12px",
      "bottom:12px",
      "z-index:2147483647",
      "display:flex",
      "align-items:center",
      "gap:6px",
      "padding:5px 10px",
      "border-radius:999px",
      "font:12px/1.2 system-ui,-apple-system,sans-serif",
      "background:rgba(20,22,26,0.86)",
      "color:#e8eaed",
      "border:1px solid rgba(255,255,255,0.12)",
      "box-shadow:0 4px 12px rgba(0,0,0,0.28)",
      "cursor:pointer",
      "user-select:none",
      "backdrop-filter:blur(6px)",
    ].join(";");
    el.title = "点击查看 Clade AI Studio Bridge 状态";

    const dot = document.createElement("span");
    dot.style.cssText = "width:7px;height:7px;border-radius:50%;background:#7b8089;display:inline-block;";
    const label = document.createElement("span");
    label.textContent = "Clade 连接中";
    el.appendChild(dot);
    el.appendChild(label);

    el.addEventListener("click", () => {
      detectEmailFromDOM();
      extractApiKeyFromDOM();
      alert(
        [
          `Clade AI Studio Bridge`,
          `桥接地址：${BRIDGE_URL}`,
          `连接状态：${state.connected ? "已连接" : "未连接 (" + (state.lastError || "等待 Clade 启动") + ")"}`,
          `账号邮箱：${state.email || "未识别"} (/u/${state.authUser})`,
          `API Key：${state.apiKey ? "已捕获" : "未捕获"}`,
          `WAA 服务：${state.waaService && state.snapshotFn ? "已就绪" : "等待初始化（如一直未就绪请刷新页面）"}`,
        ].join("\n")
      );
    });
    document.body.appendChild(el);
    badgeEl = el;
    badgeDotEl = dot;
    badgeLabelEl = label;
    return el;
  }

  function updateBadge() {
    try {
      const el = ensureBadge();
      if (!el || !badgeDotEl || !badgeLabelEl) return;
      const ready = Boolean(state.apiKey && state.waaService && state.snapshotFn);
      let dot = "#7b8089";
      let label = "Clade 未连接";
      if (state.connected) {
        if (state.busy) {
          dot = "#60a5fa";
          label = "Clade 生成中";
        } else if (ready) {
          dot = "#34d399";
          label = "Clade 已就绪";
        } else {
          dot = "#fbbf24";
          label = "Clade 等待 WAA";
        }
      }
      badgeDotEl.style.background = dot;
      badgeLabelEl.textContent = label;
    } catch {}
  }

  let pollStarted = false;
  function startBridge() {
    updateBadge();
    if (!pollStarted) {
      pollStarted = true;
      void pollLoop();
      // SPA 刚加载时邮箱和 WAA 会晚 1~3 秒出现，前 20 秒定期检查并在就绪时立即同步给 Clade
      let checks = 0;
      const syncTimer = setInterval(() => {
        checks++;
        detectEmailFromDOM();
        extractApiKeyFromDOM();
        updateBadge();
        notifyStateChanged();
        if ((state.email && state.apiKey && state.waaService && state.snapshotFn) || checks >= 15) {
          clearInterval(syncTimer);
        }
      }, 1200);
      window.addEventListener("pagehide", () => {
        bridgeRequest("POST", "/bridge/unregister", { clientId }, 1500).catch(() => {});
      });
    }
  }

  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", startBridge, { once: true });
    window.addEventListener("load", startBridge, { once: true });
  } else {
    startBridge();
  }
})();
