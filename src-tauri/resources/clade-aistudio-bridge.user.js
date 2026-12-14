// ==UserScript==
// @name         Clade AI Studio Bridge
// @namespace    https://clade.local/
// @version      0.2.0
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
  const GENERATE_CONTENT_URL =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/GenerateContent";
  const LIST_MODELS_URL =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/ListModels";
  const BENEFIT_TIER_URL =
    "https://alkalimakersuite-pa.clients6.google.com/$rpc/google.internal.alkali.applications.makersuite.v1.MakerSuiteService/GetAiStudioBenefitTier";

  // 每次页面生命周期使用全新内存 clientId，避免复制标签页冲突及刷新时旧页 pagehide 误删新会话。
  function createClientId() {
    return (
      "tab-" +
      (typeof crypto !== "undefined" && crypto.randomUUID
        ? crypto.randomUUID()
        : Math.random().toString(36).slice(2) + Date.now().toString(36))
    );
  }

  const clientId = createClientId();

  function detectAuthUserFromUrl() {
    const m = location.pathname.match(/^\/u\/(\d+)\//);
    return m ? Math.min(9, parseInt(m[1], 10) || 0) : null;
  }

  const state = {
    connected: false,
    busyCount: 0,
    lastError: "",
    waaService: null,
    snapshotFn: null,
    apiKey: "",
    authUser: detectAuthUserFromUrl() ?? 0,
    visitId: "",
    loggingBin: "",
    g1TierHeader: "",
    email: "",
    lastEmailAuthUser: -1,
    tier: "",
    activeAborts: new Map(),
  };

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
      const wiz = PAGE.WIZ_global_data;
      if (wiz && typeof wiz.WIu0Nc === "string" && wiz.WIu0Nc) {
        state.apiKey = wiz.WIu0Nc;
        return state.apiKey;
      }
      // 仅扫描 <script> 内容，避免序列化整棵 documentElement.innerHTML 引发大开销
      const scripts = document.scripts || [];
      for (let i = 0; i < scripts.length; i++) {
        const txt = scripts[i].textContent;
        if (!txt || !txt.includes("WIu0Nc")) continue;
        const m = txt.match(/"WIu0Nc"\s*:\s*"([^"]+)"/);
        if (m && m[1]) {
          state.apiKey = m[1];
          break;
        }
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
    if (state.email && state.lastEmailAuthUser === state.authUser) return state.email;
    try {
      // 仅从 Google 账号头像/导航按钮的 aria-label 提取邮箱，避免读取 document.body.innerText 触发重排或误抓聊天正文里的邮箱
      const candidates = document.querySelectorAll(
        'a[aria-label*="@"], button[aria-label*="@"], [data-email*="@"], [aria-label*="Google"][aria-label*="@"]'
      );
      for (const el of candidates) {
        const raw = el.getAttribute("data-email") || el.getAttribute("aria-label") || "";
        const m = raw.match(/[A-Z0-9._%+-]+@[A-Z0-9.-]+\.[A-Z]{2,}/i);
        if (m && m[0]) {
          state.email = m[0];
          state.lastEmailAuthUser = state.authUser;
          return state.email;
        }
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
    if ((!state.snapshotFn || !state.waaService) && PAGE.default_MakerSuite) {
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
      let handle = null;
      const done = (fn, val) => {
        if (settled) return;
        settled = true;
        clearTimeout(guardTimer);
        fn(val);
      };
      const guardTimer = setTimeout(() => {
        // 超时时必须显式 abort 底层 GM_xmlhttpRequest，防止孤儿 poll 偷领任务或乱序 POST
        try {
          if (handle && typeof handle.abort === "function") handle.abort();
        } catch {}
        done(reject, new Error("连接本机 Clade Bridge 超时"));
      }, timeoutMs + 3000);
      try {
        handle = GM_xmlhttpRequest({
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
    // 仅当 URL 明确包含 /u/N/ 时才更新 authUser，不覆盖从真实请求嗅探到的 x-goog-authuser
    const urlUser = detectAuthUserFromUrl();
    if (urlUser !== null) {
      state.authUser = urlUser;
    }
    detectEmailFromDOM();
    extractApiKeyFromDOM();
    if ((!state.snapshotFn || !state.waaService) && PAGE.default_MakerSuite) {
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

  // 单在途合并推送器（single-in-flight coalescer）：
  // 严格保序发送事件，并在有 POST 在途时自动合并后续 chunk，将数百次扩展 IPC 往返压减一个数量级；
  // 瞬时失败按同 seq 有限重试（服务端按 seq 幂等去重），收到 cancel=true 立即中止上游请求。
  function createTaskPusher(taskId) {
    let seq = 0;
    let cancelled = false;
    let pumping = false;
    let pendingText = "";
    const queue = [];
    const idleWaiters = [];

    const triggerAbort = () => {
      const abortFn = state.activeAborts.get(taskId);
      if (abortFn) {
        try {
          abortFn();
        } catch {}
      }
    };

    const sendWithRetry = async (payload) => {
      let lastErr = null;
      for (let attempt = 0; attempt < 3; attempt++) {
        try {
          const resp = await bridgeRequest(
            "POST",
            `/bridge/task/${encodeURIComponent(taskId)}/event`,
            payload,
            15000
          );
          if (resp.status === 200) {
            if (resp.responseText) {
              try {
                const data = JSON.parse(resp.responseText);
                if (data && data.cancel) {
                  cancelled = true;
                  triggerAbort();
                }
              } catch {}
            }
            return true;
          }
          lastErr = new Error(`Bridge POST 返回 HTTP ${resp.status}`);
        } catch (e) {
          lastErr = e;
        }
        if (attempt < 2) {
          await sleep(150 * (attempt + 1));
        }
      }
      cancelled = true;
      triggerAbort();
      state.lastError = String(lastErr && lastErr.message ? lastErr.message : lastErr);
      return false;
    };

    const pump = async () => {
      if (pumping) return;
      pumping = true;
      try {
        while (pendingText.length > 0 || queue.length > 0) {
          let ev = null;
          // 优先发 head（必须在 chunk 之前），其次一次性合并发出全部 pendingText，再发其余控制事件
          if (queue.length > 0 && queue[0].kind === "head") {
            ev = queue.shift();
          } else if (pendingText.length > 0) {
            const text = pendingText;
            pendingText = "";
            if (cancelled) continue;
            ev = { kind: "chunk", text };
          } else {
            ev = queue.shift();
          }
          if (!ev) continue;
          if (cancelled && ev.kind !== "done" && ev.kind !== "error") continue;
          const mySeq = seq++;
          await sendWithRetry({ seq: mySeq, ...ev });
        }
      } finally {
        pumping = false;
        while (idleWaiters.length > 0) {
          const resolve = idleWaiters.shift();
          resolve();
        }
      }
    };

    const push = (event) => {
      if (cancelled && event.kind !== "done" && event.kind !== "error") {
        return;
      }
      if (event.kind === "chunk") {
        if (event.text) {
          pendingText += event.text;
        }
      } else {
        // 如果之前有已累积的文本，在 done/error 之前先排入（pump 中会优先吐出 pendingText）
        queue.push(event);
      }
      void pump();
    };

    const flush = () => {
      if (!pumping && pendingText.length === 0 && queue.length === 0) {
        return Promise.resolve();
      }
      return new Promise((resolve) => {
        idleWaiters.push(resolve);
        void pump();
      });
    };

    return {
      push,
      flush,
      isCancelled: () => cancelled,
    };
  }

  // ---------- 6. 执行任务：list_models / generate ----------

  function pageRpcPost(url, headers, body, timeoutMs = 30000) {
    return new Promise((resolve, reject) => {
      const xhr = new NativeXHR();
      origOpen.call(xhr, "POST", url, true);
      xhr.withCredentials = true;
      xhr.timeout = timeoutMs;
      for (const [k, v] of headers) {
        origSetHeader.call(xhr, k, v);
      }
      xhr.onload = () => resolve({ status: xhr.status, text: xhr.responseText || "" });
      xhr.onerror = () => reject(new Error("浏览器网络请求失败"));
      xhr.ontimeout = () => reject(new Error(`浏览器 RPC 请求超时（${Math.round(timeoutMs / 1000)} 秒）`));
      xhr.onabort = () => reject(new Error("浏览器 RPC 请求被中止"));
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
      pusher.push({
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
      pusher.push({ kind: "error", error: String(e && e.message ? e.message : e) });
    } finally {
      await pusher.flush();
    }
  }

  async function handleGenerate(task) {
    const pusher = createTaskPusher(task.taskId);
    state.busyCount++;
    updateBadge();
    try {
      const targetUrl = task.url || GENERATE_CONTENT_URL;
      if (targetUrl !== GENERATE_CONTENT_URL) {
        throw new Error("拒绝非法的 AI Studio GenerateContent 请求地址");
      }
      const proof = await computeWaaProof(task.prompt || "", task.digest || "");
      const body = String(task.bodyPrefix || "") + JSON.stringify(proof) + String(task.bodySuffix || "");
      const headers = await buildRpcHeaders(task.g1TierHeader || "");

      const pageFetch = typeof PAGE.fetch === "function" ? PAGE.fetch.bind(PAGE) : null;
      const canStreamFetch =
        pageFetch && typeof AbortController !== "undefined" && typeof TextDecoder !== "undefined";

      if (canStreamFetch) {
        // 优先使用 fetch + ReadableStream + TextDecoder({stream:true})：零历史响应滞留、真 AbortController 取消、无 status=0 误判
        const controller = new AbortController();
        state.activeAborts.set(task.taskId, () => controller.abort());
        const IDLE_MS = 180000;
        let idleTimer = setTimeout(() => controller.abort(), IDLE_MS);
        const resetIdle = () => {
          clearTimeout(idleTimer);
          idleTimer = setTimeout(() => controller.abort(), IDLE_MS);
        };
        try {
          const hdrObj = {};
          for (const [k, v] of headers) hdrObj[k] = v;
          const resp = await pageFetch(targetUrl, {
            method: "POST",
            credentials: "include",
            headers: hdrObj,
            body,
            signal: controller.signal,
          });
          resetIdle();
          pusher.push({ kind: "head", status: resp.status });

          if (resp.body && typeof resp.body.getReader === "function") {
            const reader = resp.body.getReader();
            const decoder = new TextDecoder("utf-8");
            try {
              while (!pusher.isCancelled()) {
                const { value, done } = await reader.read();
                resetIdle();
                if (done) break;
                if (value && value.byteLength > 0) {
                  const text = decoder.decode(value, { stream: true });
                  if (text) pusher.push({ kind: "chunk", text });
                }
              }
              const tail = decoder.decode();
              if (tail && !pusher.isCancelled()) {
                pusher.push({ kind: "chunk", text: tail });
              }
            } finally {
              try {
                reader.releaseLock();
              } catch {}
            }
          } else {
            const text = await resp.text();
            if (text && !pusher.isCancelled()) {
              pusher.push({ kind: "chunk", text });
            }
          }
          pusher.push({ kind: "done", status: resp.status || 200 });
        } catch (err) {
          if (controller.signal.aborted) {
            if (pusher.isCancelled()) {
              pusher.push({ kind: "done", status: 499 });
            } else {
              pusher.push({ kind: "error", error: "AI Studio 请求空闲超时或被中止" });
            }
          } else {
            pusher.push({
              kind: "error",
              error: String(err && err.message ? err.message : "浏览器向 AI Studio 发起请求失败"),
            });
          }
        } finally {
          clearTimeout(idleTimer);
          state.activeAborts.delete(task.taskId);
        }
      } else {
        // 兼容回退 XHR：仅在 xhr.status > 0 时才发送 head，避免网络中断 readyState=4 status=0 误判为 200
        await new Promise((resolve) => {
          const xhr = new NativeXHR();
          state.activeAborts.set(task.taskId, () => xhr.abort());
          let headSent = false;
          let sentLen = 0;
          let finished = false;
          let idleTimer = setTimeout(() => xhr.abort(), 180000);
          const resetIdle = () => {
            clearTimeout(idleTimer);
            idleTimer = setTimeout(() => xhr.abort(), 180000);
          };

          const finish = (finalEvent) => {
            if (finished) return;
            finished = true;
            clearTimeout(idleTimer);
            state.activeAborts.delete(task.taskId);
            pusher.push(finalEvent);
            pusher.flush().finally(resolve);
          };

          const flushDelta = () => {
            if (finished || pusher.isCancelled()) return;
            resetIdle();
            if (!headSent && xhr.readyState >= 2 && xhr.status > 0) {
              headSent = true;
              pusher.push({ kind: "head", status: xhr.status });
            }
            const text = xhr.responseText || "";
            if (text.length > sentLen) {
              const delta = text.slice(sentLen);
              sentLen = text.length;
              pusher.push({ kind: "chunk", text: delta });
            }
          };

          origOpen.call(xhr, "POST", targetUrl, true);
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
            finish(
              pusher.isCancelled()
                ? { kind: "done", status: 499 }
                : { kind: "error", error: "AI Studio 请求空闲超时或被中止" }
            );
          };
          xhr.send(body);
        });
      }
      await pusher.flush();
    } catch (e) {
      pusher.push({ kind: "error", error: String(e && e.message ? e.message : e) });
      await pusher.flush();
    } finally {
      state.busyCount = Math.max(0, state.busyCount - 1);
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
        if (state.busyCount > 0) {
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
      // 独立心跳定时器（每 15s）：即使单次生成超过 45 秒也能维持注册活跃，绝不被 prune_stale 误判离线
      setInterval(() => {
        if (state.connected) {
          registerClient().catch(() => {});
        }
      }, 15000);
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
