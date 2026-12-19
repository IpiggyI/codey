// 对话用量统计条：输入框下方三个按钮，悬停或点击展开对应卡片，未知数据显示 —。
// 轮数、步数、计时和会话累计来自 /session/stats（只读会话记录）；最近一次请求的
// 缓存、上下文和费用来自 Codex thread/tokenUsage/updated 通知，缓存剩余时间以
// stats.lastModelRequest 中与通知对上的请求时间为锚点。会话 id 取自可见 composer。
(() => {
  const PROBE_KEY = "__codeyConversationStats";
  const VERSION = 5;
  const previous = window[PROBE_KEY];
  if (previous?.installed && (previous.version === VERSION || !previous.dispose)) return;
  previous?.dispose?.();

  const barId = "codey-conversation-stats";
  const styleId = "codey-conversation-stats-styles";
  const overlayId = `${barId}-overlay`;
  const styleScope = `:is(#${barId}, #${overlayId})`;
  const conversationAttribute = "data-above-composer-conversation-id";
  // 与 codey-inject.js 的会话识别保持同一优先级：先看可见 composer，再看
  // 会话元素属性、活动侧边栏项，最后退回 URL。
  const sessionIdAttributes = [
    conversationAttribute,
    "data-conversation-id",
    "data-response-annotation-conversation",
  ];
  const sessionAttributeSelector = sessionIdAttributes
    .map((attribute) => `[${attribute}]`)
    .join(",");
  const activeThreadSelector = '[data-app-action-sidebar-thread-active="true"]';
  const conversationTurnSelector = "[data-turn-key]";
  const contextAttributes = [
    ...sessionIdAttributes,
    "data-app-action-sidebar-thread-active",
    "data-app-action-sidebar-thread-id",
    "hidden",
    "aria-hidden",
  ];
  // 空闲时结果连续不变就逐步放慢（3s → 6s → 12s）；发送消息后立即恢复快速
  // 轮询一段时间，所以新一轮的开始不依赖空闲间隔。
  const POLL_IDLE_MS = 3_000;
  const POLL_IDLE_MAX_MS = 12_000;
  const POLL_ACTIVE_MS = 1_100;
  const SUBMIT_POLL_DELAY_MS = 300;
  const SUBMIT_WATCH_MS = 15_000;
  const RESCAN_DEBOUNCE_MS = 120;
  // 切换会话后最多保留旧文本这么久，等新会话首包返回，避免先闪一帧「—」。
  const LOADING_CLEAR_DELAY_MS = 20;
  // 按输入区宽度分三档：宽度不超过阈值时收紧。
  const COMPACT_MAX_WIDTH = 459;
  const MINIMAL_MAX_WIDTH = 309;
  const settingsPath = "/settings/get";
  const accountIdentityPath = "/account/identity";
  const configChangedEvent = "codey:config-changed";
  // 会话记录与用量通知来自同一事件；记录可读前的短暂窗口用几次快速重读覆盖。
  const cacheAnchorRetryMs = 500;
  const cacheAnchorMaxAttempts = 6;
  const cacheValidMinutesMin = 1;
  const cacheValidMinutesMax = 180;
  const cacheValidMinutesDefault = 30;
  const cacheWarnElapsedRatio = 0.75;
  const cacheHotElapsedRatio = 0.90;
  const tokenUsageNotificationMethod = "thread/tokenUsage/updated";
  const tokenUsageNotificationMethods = [tokenUsageNotificationMethod];
  const tokenUsageFields = [
    ["totalTokens", "total_tokens"],
    ["inputTokens", "input_tokens"],
    ["cachedInputTokens", "cached_input_tokens"],
    ["outputTokens", "output_tokens"],
    ["totalCostUsd", "total_cost_usd"],
  ];

  let statsElement = null;
  let composerHost = null;
  let observedHost = null;
  let hostResizeObserver = null;
  let barPositionedForHost = null;
  let barGeometryDirty = true;
  let cachedAnchor = null;
  let contextDirty = true;
  let currentDensity = "full";
  let breakpointDensity = "full";
  let lastBarWidth = 0;
  let fitPending = false;
  let dockedBottom = 10;
  let resizePending = false;
  let currentSessionId = "";
  let stats = null;
  let pollTimer = 0;
  let rescanTimer = 0;
  let clearTimer = 0;
  let positionFrame = 0;
  let cacheTimer = 0;
  let fetchInFlight = false;
  let lastFetchOk = false;
  let lastResult = null;
  let sessionGeneration = 0;
  let fetchAttempted = false;
  let idleStreak = 0;
  let lastStatsKey = "";
  let watchUntil = 0;
  let disposed = false;
  const invalidateContext = () => {
    contextDirty = true;
    barGeometryDirty = true;
  };
  let providerId = "";
  // 设置返回前保持 undefined；身份接口带回同名字段时以身份接口为准。
  let providerUsesOfficialAuth;
  let accountIdentity = null;
  let cacheValidMinutes = cacheValidMinutesDefault;
  const usageByThread = new Map();
  // 每个会话：{ status: "ok", at, request } 或 { status: "unknown", reason }。
  const cacheAnchorByThread = new Map();
  // 收到通知后尚未对上会话记录的会话及已重读次数。
  const anchorAttempts = new Map();
  const boundNotificationTargets = new Map();
  // 经会话管理器绑定的订阅跨 composer 共享；其余来自 composer 的 requestClient。
  const managerNotificationTargets = new Set();
  let notificationSubscribePromise = null;
  let sessionManagerBound = false;
  let usageSelection = null;
  let usageError = null;
  let storedUsageRead = "";
  const listeners = [];
  const listen = (target, type, handler, options) => {
    target.addEventListener?.(type, handler, options);
    listeners.push(() => target.removeEventListener?.(type, handler, options));
  };

  const isRendered = (element) => (
    element instanceof HTMLElement
    && element.getClientRects().length > 0
  );

  const visibleSessionElement = (selector) => {
    const first = document.querySelector(selector);
    if (isRendered(first)) return first;
    return [...document.querySelectorAll(selector)].find(isRendered);
  };

  const composerInputSelector =
    "textarea, [contenteditable='true'], [role='textbox']";
  const fallbackSessionAttributes = sessionIdAttributes.slice(1);
  const fallbackSessionAttributeSelector = fallbackSessionAttributes
    .map((attribute) => `[${attribute}]`)
    .join(", ");
  const rescanNodeSelector = [
    sessionAttributeSelector,
    activeThreadSelector,
    composerInputSelector,
  ].join(", ");

  const isVisibleComposerInput = (input, viewportHeight) => {
    if (!(input instanceof HTMLElement) || input.isConnected === false) return false;
    if (input.closest?.("[hidden], [aria-hidden='true']")) return false;
    const rect = input.getBoundingClientRect?.();
    if (!rect || rect.width <= 0 || rect.height <= 0) return false;
    if (viewportHeight > 0 && (rect.bottom <= 0 || rect.top >= viewportHeight)) {
      return false;
    }
    return true;
  };

  // 锚点是只带数据属性的标记元素，自身通常没有布局矩形，不能用
  // getClientRects 判断。当前对话的判定标准是锚点所在 composer 容器内
  // 存在视口内可见的输入框；Codex 保留的非活动会话不满足这一点。
  // 上次找到的输入框缓存在锚点上，仍可见时不再遍历容器。
  const visibleComposerInput = (anchor) => {
    const host = anchor?.parentElement || anchor;
    if (!host) return null;
    const viewportHeight =
      window.innerHeight || document.documentElement.clientHeight || 0;
    const cachedInput = anchor?.__codeyVisibleComposerInput;
    if (
      cachedInput
      && host.contains?.(cachedInput) !== false
      && isVisibleComposerInput(cachedInput, viewportHeight)
    ) {
      return cachedInput;
    }
    for (const input of host.querySelectorAll?.(composerInputSelector) || []) {
      if (!isVisibleComposerInput(input, viewportHeight)) continue;
      if (anchor) anchor.__codeyVisibleComposerInput = input;
      return input;
    }
    if (anchor) anchor.__codeyVisibleComposerInput = null;
    return null;
  };

  const findVisibleComposerAnchor = () => {
    for (const anchor of document.querySelectorAll(`[${conversationAttribute}]`)) {
      if (visibleComposerInput(anchor)) return anchor;
    }
    return null;
  };

  const callBridge = (path, payload = {}, options = {}) => {
    if (typeof window.__codeySharedRuntime?.callBridge === "function") {
      return window.__codeySharedRuntime.callBridge(path, payload, options);
    }
    if (typeof window.__codexSessionDeleteBridge === "function") {
      return window.__codexSessionDeleteBridge(path, payload, options);
    }
    return Promise.resolve({ status: "failed", message: "Codey bridge unavailable" });
  };

  const withTimeout = (promise, ms, message) => {
    let timer = 0;
    const timeout = new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(message)), ms);
    });
    return Promise.race([promise, timeout]).finally(() => clearTimeout(timer));
  };

  const normalizeSessionId = (value) => (
    String(value || "").trim().replace(/^local:/, "").trim()
  );

  const resolveSessionId = (anchor = findVisibleComposerAnchor()) => {
    // 可见输入框的空标识表示会话尚未建立，不从旧 URL 或侧边栏取回旧会话。
    if (anchor) return normalizeSessionId(anchor.getAttribute(conversationAttribute));
    // 一次查询取回全部后备属性的候选，再按属性优先级挑选可见元素。
    const renderedCandidates = [
      ...(document.querySelectorAll?.(fallbackSessionAttributeSelector) || []),
    ].filter(isRendered);
    for (const attribute of fallbackSessionAttributes) {
      const value = renderedCandidates
        .find((element) => element.hasAttribute?.(attribute))
        ?.getAttribute(attribute);
      const normalized = normalizeSessionId(value);
      if (normalized) return normalized;
    }
    const activeThread = visibleSessionElement(activeThreadSelector)
      ?.getAttribute("data-app-action-sidebar-thread-id");
    if (activeThread) return normalizeSessionId(activeThread);
    const match = location.pathname.match(/(?:\/local\/|\/c\/|\/conversation\/|\/session\/)([A-Za-z0-9_-]+)/);
    if (match) return match[1];
    const params = new URLSearchParams(location.search);
    return normalizeSessionId(params.get("conversation_id") || params.get("session_id"));
  };

  const cachedAnchorStillValid = (anchor) => {
    if (!anchor || anchor.isConnected === false) return false;
    const host = anchor.parentElement || anchor;
    if (!host || host.isConnected === false || (composerHost && host !== composerHost)) return false;
    const cachedInput = anchor.__codeyVisibleComposerInput;
    if (
      !(cachedInput instanceof HTMLElement)
      || cachedInput.isConnected === false
      || host.contains?.(cachedInput) === false
      || cachedInput.closest?.("[hidden], [aria-hidden='true']")
    ) {
      return false;
    }
    return true;
  };

  // DOM 与窗口状态未变动时复用已确认的可见 composer 锚点，避免 1.1s 轮询
  // 反复扫描全页并触发 getBoundingClientRect；sessionId 仍实时从属性读取。
  const resolveSessionContext = (force = false) => {
    if (!force && !contextDirty && cachedAnchorStillValid(cachedAnchor)) {
      return {
        anchor: cachedAnchor,
        sessionId: normalizeSessionId(cachedAnchor.getAttribute(conversationAttribute)),
      };
    }
    const anchor = findVisibleComposerAnchor();
    cachedAnchor = anchor;
    contextDirty = false;
    return { anchor, sessionId: resolveSessionId(anchor) };
  };

  const ensureStyle = () => {
    if (document.getElementById(styleId)) return;
    const style = document.createElement("style");
    style.id = styleId;
    const reducedMotion = `${styleScope} .codey-cs-details { animation: none; }`;
    style.textContent = `
      [data-codex-composer-root] > [${conversationAttribute}] ~ :last-child { margin-bottom: 34px !important; }
      ${styleScope} { --cs-text: var(--text-primary, CanvasText); --cs-muted: color-mix(in srgb, var(--cs-text) 60%, transparent); --cs-line: color-mix(in srgb, var(--cs-text) 11%, transparent); --cs-surface: color-mix(in srgb, var(--bg-primary, Canvas) 97%, var(--cs-text)); -webkit-app-region: no-drag !important; pointer-events: auto !important; position: relative; box-sizing: border-box; width: 100%; min-width: 0; padding: 5px 4px 0; color: var(--cs-text); font: 12px/1.5 -apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", sans-serif; font-variant-numeric: tabular-nums; }
      #${barId} { position: fixed; left: 0; bottom: 10px; z-index: 20; pointer-events: none !important; }
      ${styleScope} *, ${styleScope} *::before { box-sizing: border-box; }
      ${styleScope}[hidden], ${styleScope} [hidden] { display: none !important; }
      ${styleScope} .codey-cs-groups { pointer-events: auto !important; display: flex; flex-wrap: nowrap; justify-content: center; align-items: center; gap: 2px 10px; width: fit-content; max-width: 100%; overflow: hidden; margin: 0 auto; }
      ${styleScope} button { font: inherit; color: inherit; cursor: pointer; }
      ${styleScope} .codey-cs-summary { display: inline-flex; align-items: center; justify-content: center; flex-wrap: nowrap; flex: none; gap: 6px; min-width: 0; max-width: 100%; padding: 4px 9px; white-space: nowrap; border: 0; border-radius: 999px; background: transparent; color: var(--cs-muted); text-align: center; }
      ${styleScope} .codey-cs-summary:hover, ${styleScope} .codey-cs-summary[data-codey-expanded="true"] { background: color-mix(in srgb, var(--cs-text) 5%, transparent); color: color-mix(in srgb, var(--cs-text) 72%, transparent); }
      ${styleScope} button:focus-visible { outline: 2px solid var(--cs-text); outline-offset: 2px; }
      ${styleScope} .codey-cs-icon { display: inline-block; width: 15px; height: 15px; flex: 0 0 15px; background: currentColor; mask: var(--cs-icon) center / contain no-repeat; }
      ${styleScope} .codey-cs-metric { min-width: 0; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
      #${barId}:is([data-density="compact"], [data-density="minimal"]) .codey-cs-groups { gap: 2px 4px; }
      #${barId}:is([data-density="compact"], [data-density="minimal"]) .codey-cs-summary { gap: 4.5px; padding-inline: 7px; font-size: 11.5px; }
      #${barId}:is([data-density="compact"], [data-density="minimal"]) .codey-cs-icon { width: 12.5px; height: 12.5px; flex-basis: 12.5px; }
      #${barId}[data-density="minimal"] .codey-cs-summary { flex: 0 1 auto; gap: 4px; padding-inline: 6px; font-size: 11px; overflow: hidden; }
      ${styleScope} .codey-cs-details { -webkit-app-region: no-drag !important; pointer-events: auto !important; position: fixed; inset: auto; margin: 0; z-index: 1000; width: min(250px, calc(100vw - 24px)); max-height: calc(100dvh - 24px); overflow: auto; padding: 15px 16px 13px; color: var(--cs-text); background: var(--cs-surface); border: 1px solid var(--cs-line); border-radius: 15px; box-shadow: 0 5px 20px #0000000d; user-select: text; animation: codey-cs-enter 150ms ease-out; }
      @keyframes codey-cs-enter { from { opacity: 0; transform: translateY(4px); } to { opacity: 1; transform: none; } }
      ${styleScope} .codey-cs-heading { display: flex; align-items: center; gap: 8px; padding-bottom: 11px; margin-bottom: 10px; border-bottom: 1px solid var(--cs-line); }
      ${styleScope} .codey-cs-heading strong { font-size: 13px; font-weight: 550; white-space: nowrap; }
      ${styleScope} .codey-cs-heading-total { margin-left: auto; font-size: 13px; text-align: right; }
      ${styleScope} dl { margin: 0; }
      ${styleScope} .codey-cs-detail-row { display: flex; justify-content: space-between; gap: 14px; padding: 4px 0; }
      ${styleScope} dt { color: var(--cs-muted); }
      ${styleScope} dd { margin: 0; text-align: right; color: color-mix(in srgb, var(--cs-text) 72%, transparent); overflow-wrap: anywhere; }
      @media (max-width: 480px) { ${styleScope} .codey-cs-details { padding: 14px; } }
      :root[data-reduced-motion="true"] { ${reducedMotion} }
      @media (prefers-reduced-motion: reduce) { ${reducedMotion} }
    `;
    document.documentElement.appendChild(style);
  };

  // 卡片按表定稿：每张一个无分节标题的行列表，同类项相邻，时间相关项放在一起。
  const cards = [
    ["activity", "最近一轮统计", [
      ["modelDuration", "模型用时"], ["toolDuration", "工具调用用时"], ["requestDuration", "最近一次用时"],
      ["turnSpeed", "平均速度（本轮）"], ["requestSpeed", "最近一次速度"], ["turnReasoning", "本轮推理"],
    ]],
    ["tokens", "Token 用量", [
      ["sessionCacheRate", "会话缓存命中"], ["requestCacheRate", "最近一次缓存命中"],
      ["uncachedInputTokens", "新增输入"], ["cachedInputTokens", "缓存读取"], ["outputTokens", "输出"],
      ["requestTokens", "最近一次 新增输入/输出"],
    ]],
    ["session", "会话", [
      ["account", "账号"], ["startedAt", "开始时间"], ["lastReplyAt", "上次回复"], ["context", "上下文"],
      ["cacheRemaining", "缓存剩余时间"],
      ["compactionCount", "压缩次数"], ["cost", "会话费用估算"],
    ]],
  ];

  const resolveDensity = (width) => (
    !(width > 0) ? "full"
      : width <= MINIMAL_MAX_WIDTH ? "minimal"
      : width <= COMPACT_MAX_WIDTH ? "compact"
      : "full"
  );

  // 输入区宽度变化不一定伴随窗口 resize（侧栏拖拽、右侧面板开合），
  // 所以对当前 composer 容器挂一个尺寸观察器。
  const syncHostObserver = (host) => {
    const nextHost = host?.isConnected !== false ? host || null : null;
    if (observedHost === nextHost) return;
    if (observedHost && hostResizeObserver) hostResizeObserver.unobserve?.(observedHost);
    observedHost = nextHost;
    if (!observedHost) return;
    const Observer = typeof ResizeObserver === "function" ? ResizeObserver : window.ResizeObserver;
    if (typeof Observer !== "function") return;
    hostResizeObserver ||= new Observer(() => {
      if (disposed || !statsElement || statsElement.hidden) return;
      barGeometryDirty = true;
      resizePending = true;
      schedulePanelPosition();
    });
    hostResizeObserver.observe(observedHost);
  };

  const setStyle = (element, name, value) => {
    const written = element.__codeyCsStyle ||= {};
    if (written[name] === value) return;
    written[name] = value;
    element.style.setProperty?.(name, value);
  };

  // 真实 DOM 才有布局宽度；没有时只按断点分档。用属性存在性判断，不触发布局读取。
  const canMeasureFit = () => Boolean(statsElement?.__codeyCs?.groups && "scrollWidth" in statsElement.__codeyCs.groups);

  const groupsOverflow = (groups) => groups.scrollWidth > groups.clientWidth + 1;

  const applyDensity = (bar, density) => {
    currentDensity = density;
    setValue(bar.dataset, "density", density);
    syncSummaryText(bar);
  };

  // 从断点档位起，内容超出可用宽度就收紧一档；minimal 仍放不下时由样式省略号截断。
  // 只在帧回调里执行，每帧最多一次，避免交错读写布局。
  const fitDensity = (bar) => {
    const groups = bar?.__codeyCs?.groups;
    if (!groups || !canMeasureFit()) return;
    const order = ["full", "compact", "minimal"];
    for (let index = order.indexOf(breakpointDensity); index < order.length; index += 1) {
      applyDensity(bar, order[index]);
      if (index === order.length - 1 || !groupsOverflow(groups)) return;
    }
  };

  // 文字或宽度变化后请求下一帧重新适配。
  const requestFit = () => {
    if (disposed || !canMeasureFit()) return;
    fitPending = true;
    requestFrame();
  };

  // 状态条常驻挂载在 body 并固定在会话底部，避免随会话切换反复从旧
  // composer 容器卸载并重新插入新容器；水平范围跟随当前可见 composer。
  // 返回档位是否变化，由调用方决定是否重写摘要文字。
  const positionBar = (
    host = composerHost?.isConnected ? composerHost : findVisibleComposerAnchor()?.parentElement,
    anchor = null,
    force = false,
  ) => {
    if (!statsElement || !host) {
      syncHostObserver(null);
      barPositionedForHost = null;
      barGeometryDirty = true;
      return false;
    }
    composerHost = host;
    syncHostObserver(host);
    if (
      !force
      && !barGeometryDirty
      && host === barPositionedForHost
      && host.isConnected !== false
      && statsElement.isConnected
    ) {
      return false;
    }
    const rect = host.getBoundingClientRect?.();
    if (!rect || rect.width <= 0) return false;
    barPositionedForHost = host;
    barGeometryDirty = false;
    const width = Math.round(rect.width);
    // 宽度或断点档位变化时从断点档位重新按内容适配；否则沿用上次适配结果。
    const nextBreakpoint = resolveDensity(width);
    const refit = nextBreakpoint !== breakpointDensity || width !== lastBarWidth;
    breakpointDensity = nextBreakpoint;
    lastBarWidth = width;
    let densityChanged = false;
    if (refit) {
      densityChanged = nextBreakpoint !== currentDensity;
      currentDensity = nextBreakpoint;
      setValue(statsElement.dataset, "density", nextBreakpoint);
      if (canMeasureFit()) fitPending = true;
    }
    setStyle(statsElement, "left", `${Math.round(rect.left)}px`);
    setStyle(statsElement, "width", `${width}px`);
    const viewportHeight = window.innerHeight || document.documentElement.clientHeight || 0;
    // 状态条脱离文档流后，输入卡片下方靠样式预留 34px；底边距取卡片实际留白，
    // 只接受 4 到 32px 的合理间距。
    const card = host.lastElementChild;
    const slotBottom = card && card !== anchor
      ? (card.getBoundingClientRect?.().bottom ?? rect.bottom) + 34
      : rect.bottom;
    const bottomGap = viewportHeight - slotBottom;
    if (viewportHeight > 0 && bottomGap >= 4 && bottomGap <= 32) {
      dockedBottom = Math.round(bottomGap);
    }
    setStyle(statsElement, "bottom", `${dockedBottom}px`);
    return densityChanged;
  };

  const ensureBar = (anchor = findVisibleComposerAnchor()) => {
    const host = anchor?.parentElement;
    if (!host) return null;
    composerHost = host;
    const root = document.body || document.documentElement;
    let bar = document.getElementById(barId) || statsElement;
    if (!bar?.__codeyCs) {
      bar = document.createElement("div");
      bar.id = barId;
      bar.className = "codey-conversation-stats";
      const make = (tag, className, text, parent) => {
        const element = document.createElement(tag);
        element.className = className;
        if (text) element.textContent = text;
        parent?.appendChild(element);
        return element;
      };
      const groups = make("div", "codey-cs-groups", "", bar);
      // 浮层独立于 composer，避免 transform 改变 fixed 坐标系或 overflow 裁切。
      const overlay = make("div", "", "", root);
      overlay.id = overlayId;
      overlay.style.display = "contents";
      const refs = { groups, overlay, buttons: {}, panels: {}, fields: {}, rows: {}, active: null, pinned: false, closeTimer: 0 };
      // Tabler Icons v3.45.0 (MIT), matching the existing application icon family.
      const paths = {
        activity: ["M3 12a9 9 0 1 0 18 0a9 9 0 1 0 -18 0", "M11 12a1 1 0 1 0 2 0a1 1 0 1 0 -2 0", "M13.41 10.59l2.59 -2.59", "M7 12a5 5 0 0 1 5 -5"],
        tokens: ["M4 6a8 3 0 1 0 16 0a8 3 0 1 0 -16 0", "M4 6v6a8 3 0 0 0 16 0v-6", "M4 12v6a8 3 0 0 0 16 0v-6"],
        session: ["M8 9h8", "M8 13h6", "M18 4a3 3 0 0 1 3 3v8a3 3 0 0 1 -3 3h-5l-5 3v-3h-2a3 3 0 0 1 -3 -3v-8a3 3 0 0 1 3 -3h12"],
      };
      const icon = (kind, parent) => {
        const element = make("span", "codey-cs-icon", "", parent);
        element.setAttribute("aria-hidden", "true");
        const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round">${paths[kind].map(d => `<path d="${d}"/>`).join("")}</svg>`;
        element.style.setProperty?.("--cs-icon", `url("data:image/svg+xml,${encodeURIComponent(svg)}")`);
      };
      const separator = (parent) => {
        const element = make("span", "codey-cs-separator", "·", parent);
        element.setAttribute("aria-hidden", "true");
        return element;
      };
      for (const [kind, title, fields] of cards) {
        const button = make("button", `codey-cs-summary codey-cs-${kind}-summary`, "", groups);
        button.type = "button";
        // 展开状态不写 aria-expanded：Codex 的 :has([aria-expanded="true"]) 规则会让
        // 每次切换触发整页样式重算。读屏的展开状态改由下方 popovertarget 关联推导。
        button.setAttribute("data-codey-expanded", "false");
        button.setAttribute("aria-controls", `${barId}-${kind}`);
        icon(kind, button);
        if (kind === "activity") {
          refs.activity = make("span", "codey-cs-metric codey-cs-activity", "— 轮 · — 步", button);
          refs.activity.title = "轮数为会话总轮数，步数和速度为最近一轮统计。";
          separator(button);
          refs.speed = make("span", "codey-cs-metric codey-cs-speed", "—", button);
        } else if (kind === "tokens") {
          refs.total = make("span", "codey-cs-metric codey-cs-total", "—", button);
          separator(button);
          const cache = make("span", "codey-cs-metric", "", button);
          refs.cacheLabel = make("span", "codey-cs-cache-label", "缓存命中 ", cache);
          refs["cache-rate"] = make("span", "codey-cs-cache-rate", "—", cache);
        } else {
          refs.cost = make("span", "codey-cs-metric codey-cs-cost", "", button);
          refs.cost.hidden = true;
          refs.costSeparator = separator(button);
          refs.costSeparator.hidden = true;
          refs.contextSummary = make("span", "codey-cs-metric codey-cs-context", "—", button);
          refs.contextSummary.title = "上下文占用";
        }
        const panel = make("section", "codey-cs-details", "", overlay);
        panel.id = `${barId}-${kind}`;
        panel.hidden = true;
        if (typeof panel.showPopover === "function") {
          panel.setAttribute("popover", "manual");
          // 只建立关联让无障碍树随浮层开合报告展开状态；点击的默认切换在下方阻止，开合仍由 setExpanded 控制。
          button.popoverTargetElement = panel;
        }
        panel.setAttribute("aria-label", title);
        const heading = make("div", "codey-cs-heading", "", panel);
        icon(kind, heading);
        make("strong", "", title, heading);
        if (kind === "tokens") {
          refs.fields.totalTokens = make("span", "codey-cs-heading-total", "—", heading);
          refs.fields.totalTokens.setAttribute("data-field", "totalTokens");
        }
        const list = make("dl", "", "", panel);
        for (const [key, label] of fields) {
          const row = make("div", "codey-cs-detail-row", "", list);
          row.setAttribute("data-row", key);
          make("dt", "", label, row);
          refs.rows[key] = row;
          refs.fields[key] = make("dd", "", "—", row);
          refs.fields[key].setAttribute("data-field", key);
        }
        refs.buttons[kind] = button;
        refs.panels[kind] = panel;
        const preview = () => { clearTimeout(refs.closeTimer); if (!refs.pinned && !refs.restoringFocus) setExpanded(true, false, kind); };
        const leave = () => { clearTimeout(refs.closeTimer); refs.closeTimer = setTimeout(() => { if (!refs.pinned) setExpanded(false); }, 350); };
        button.addEventListener("pointerenter", preview);
        button.addEventListener("focus", preview);
        button.addEventListener("pointerleave", leave);
        button.addEventListener("blur", (event) => { if (!panel.contains(event.relatedTarget)) leave(); });
        panel.addEventListener("pointerenter", () => clearTimeout(refs.closeTimer));
        panel.addEventListener("pointerleave", leave);
        button.addEventListener("click", (event) => {
          event.preventDefault();
          const close = refs.active === kind && refs.pinned;
          setExpanded(!close, false, kind);
          refs.pinned = !close;
        });
      }
      refs.rows.cost.hidden = true;
      bar.__codeyCs = refs;
    }
    const needsMeasure = bar.parentElement !== root || bar.hidden === true;
    if (bar.parentElement !== root) {
      if (statsElement) setExpanded(false);
      root.appendChild(bar);
    }
    const overlay = bar.__codeyCs.overlay;
    if (!overlay.isConnected) {
      setExpanded(false);
      root.appendChild(overlay);
    }
    statsElement = bar;
    positionBar(host, anchor, needsMeasure);
    return bar;
  };

  const containsStats = (target) => Boolean(target && (
    statsElement?.contains(target) || statsElement?.__codeyCs?.overlay.contains(target)
  ));

  const syncPanelTheme = () => {
    const overlay = statsElement?.__codeyCs?.overlay;
    const computed = statsElement && window.getComputedStyle?.(statsElement);
    if (!overlay || !computed) return;
    for (const name of ["--text-primary", "--bg-primary", "--cs-text", "--cs-muted", "--cs-line", "--cs-surface"]) {
      const value = computed.getPropertyValue(name).trim();
      if (overlay.style.getPropertyValue(name) === value) continue;
      if (value) overlay.style.setProperty(name, value);
      else overlay.style.removeProperty(name);
    }
    setValue(overlay.style, "colorScheme", computed.colorScheme);
  };

  // 条上的会话累计沿用上游格式；卡片中来自原输入栏芯片的数值沿用芯片格式。
  const formatTotalTokens = (value) => {
    if (value == null || !Number.isFinite(value)) return "—";
    if (value < 1_000) return `${Math.round(value)}`;
    if (value < 999_500) return `${(value / 1_000).toFixed(value < 10_000 ? 1 : 0)}k`;
    return `${(value / 1_000_000).toFixed(1)}M`;
  };

  const decimal = (value, fractionDigits) =>
    value.toFixed(fractionDigits).replace(/\.?0+$/u, "");

  const formatTokenCount = (value) => {
    const sign = value < 0 ? "-" : "";
    const absolute = Math.abs(value);
    if (absolute < 1_000) return `${sign}${Math.round(absolute)}`;
    // 接近一百万时四舍五入会显示成 1000k，提前切换到 M。
    if (absolute < 999_500) return `${sign}${decimal(absolute / 1_000, 1)}k`;
    if (absolute < 1_000_000_000) return `${sign}${decimal(absolute / 1_000_000, 1)}M`;
    return `${sign}${decimal(absolute / 1_000_000_000, 1)}B`;
  };

  const positionPanel = (anchor, onlyIfMoved = false) => {
    const refs = statsElement?.__codeyCs;
    if (!refs?.active) return;
    if (!statsElement.isConnected || !(anchor === undefined ? findVisibleComposerAnchor() : anchor)) { setExpanded(false); return; }
    syncPanelTheme();
    const panel = refs.panels[refs.active];
    const rect = refs.buttons[refs.active].getBoundingClientRect();
    const height = window.innerHeight || document.documentElement.clientHeight;
    const width = window.innerWidth || document.documentElement.clientWidth;
    const placement = [refs.active, rect.left, rect.top, rect.width, rect.height, width, height].join(":");
    if (onlyIfMoved && refs.placement === placement) return;
    refs.placement = placement;
    // 气泡贴近入口，鼠标可以直接移入；只覆盖编辑器，不推动页面布局。
    const available = Math.max(80, rect.top - 20);
    // 先更新高度上限再测量：窗口变高时沿用旧上限会把浮层推到入口下方。
    panel.style.maxHeight = `${Math.min(height - 24, available)}px`;
    const panelRect = panel.getBoundingClientRect();
    panel.style.left = `${Math.max(12, Math.min(rect.left + (rect.width - panelRect.width) / 2, width - panelRect.width - 12))}px`;
    panel.style.top = `${Math.max(12, rect.top - Math.min(panelRect.height, available) - 8)}px`;
  };

  // 滚动和缩放事件可能一帧多次，合并到下一帧测量一次。
  const runFrame = () => {
    positionFrame = 0;
    const shouldPositionBar = resizePending;
    resizePending = false;
    if (disposed) return;
    const densityChanged = shouldPositionBar ? positionBar(undefined, null, true) : false;
    if (densityChanged && statsElement && !clearTimer) syncSummaryText(statsElement);
    if (fitPending) {
      fitPending = false;
      if (statsElement && !statsElement.hidden && !clearTimer) fitDensity(statsElement);
    }
    if (statsElement?.__codeyCs?.active) positionPanel();
  };

  const requestFrame = () => {
    if (disposed || positionFrame) return;
    positionFrame = window.requestAnimationFrame(runFrame);
  };

  // 窗口缩放或 composer 尺寸变化时同一帧里先重新定位状态条，再适配档位，最后定位浮层。
  const schedulePanelPosition = (event) => {
    if (disposed) return;
    if (event?.type === "resize" && statsElement && !statsElement.hidden) {
      barGeometryDirty = true;
      resizePending = true;
    }
    const active = Boolean(statsElement?.__codeyCs?.active);
    if (positionFrame || (!active && !resizePending && !fitPending)) return;
    // 浮层内部滚动不会移动入口。
    if (event?.type === "scroll" && containsStats(event.target)) return;
    requestFrame();
  };

  const setExpanded = (expanded, restoreFocus = false, kind = null) => {
    if (positionFrame && !resizePending && !fitPending) {
      window.cancelAnimationFrame(positionFrame);
      positionFrame = 0;
    }
    const refs = statsElement?.__codeyCs;
    if (!refs) return;
    const active = kind || refs.active || "activity";
    clearTimeout(refs.closeTimer);
    refs.active = expanded ? active : null;
    if (!expanded) refs.pinned = false;
    for (const key of Object.keys(refs.panels)) {
      const panel = refs.panels[key];
      const visible = expanded && key === active;
      if (!visible && panel.hasAttribute("popover") && panel.matches(":popover-open")) panel.hidePopover();
      setHidden(panel, !visible);
      if (visible && panel.hasAttribute("popover") && !panel.matches(":popover-open")) {
        try { panel.showPopover(); } catch { panel.removeAttribute("popover"); }
      }
      setAttribute(refs.buttons[key], "data-codey-expanded", String(visible));
    }
    if (expanded) positionPanel();
    else if (restoreFocus) {
      refs.restoringFocus = true;
      refs.buttons[active].focus?.({ preventScroll: true });
      refs.restoringFocus = false;
    }
  };

  const resetSession = (sessionId) => {
    currentSessionId = sessionId;
    sessionGeneration += 1;
    stats = null;
    lastResult = null;
    lastFetchOk = false;
    fetchAttempted = false;
    idleStreak = 0;
    lastStatsKey = "";
    clearTimeout(clearTimer);
    clearTimer = 0;
    setExpanded(false);
  };

  // 会话切换时若旧会话已有统计数据，先保留当前文本最多 LOADING_CLEAR_DELAY_MS
  // 等新会话首包返回，避免本地桥接返回前先闪一帧「—」并触发宽度跳变；
  // 超时未返回再清空旧值。
  const switchSession = (sessionId, anchor) => {
    const hadStats = stats !== null;
    resetSession(sessionId);
    barGeometryDirty = true;
    if (hadStats && sessionId && anchor && statsElement) {
      setHidden(statsElement, false);
      positionBar(anchor.parentElement, anchor, true);
      clearTimer = setTimeout(() => {
        clearTimer = 0;
        if (!disposed && !fetchAttempted) render();
      }, LOADING_CLEAR_DELAY_MS);
      return;
    }
    render(anchor);
  };

  const formatSpeedNumber = (value) => (
    value == null || !Number.isFinite(value) || value < 0
      ? null
      : `${value >= 100 ? Math.round(value) : value.toFixed(1)}`
  );

  // 摘要速度随档位缩短单位：full 与 compact 为 tok/s，minimal 为 /s；
  // 无速度时 compact 起缩短状态词。
  const formatSummarySpeed = ({ speedNum, speedPrefix, running, stale }, density) => {
    if (speedNum != null) {
      return `${speedPrefix}${speedNum}${density === "minimal" ? "/s" : " tok/s"}`;
    }
    if (!running) return "—";
    if (stale) return density === "full" ? "更新暂停" : "暂停";
    return density === "minimal" ? "生成" : "生成中";
  };

  // 缓存读占输入总量的百分比；记录未提供缓存字段时返回 null，显示未知而不是 0%。
  const cacheRatePercent = (input, cached) => {
    if (input == null || cached == null || input <= 0 || cached < 0 || cached > input) return null;
    return `${Math.round((cached / input) * 100)}%`;
  };

  const toneColor = (tone) => {
    if (tone === "hot") return "#ff3b30";
    if (tone === "warn") return "#ffbf00";
    return "#22c55e";
  };

  const formatRequestSpeed = (rate) => {
    const oneDecimal = rate.toFixed(1);
    return rate >= 10 || Number(oneDecimal) >= 10
      ? `${Math.round(rate)} tok/s`
      : `${oneDecimal} tok/s`;
  };

  const formatRequestDuration = (seconds) => {
    if (seconds < 59.95) return `${seconds.toFixed(1)}s`;
    const total = Math.round(seconds);
    if (total < 3600) return `${Math.floor(total / 60)}m ${total % 60}s`;
    return `${Math.floor(total / 3600)}h ${Math.floor((total % 3600) / 60)}m`;
  };

  const formatDateTime = (ms) => {
    const date = new Date(ms);
    const pad = (value) => String(value).padStart(2, "0");
    return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`
      + ` ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
  };

  const normalizeCacheValidMinutes = (value) => {
    const minutes = Number(value);
    if (!Number.isFinite(minutes)) return cacheValidMinutesDefault;
    return Math.min(cacheValidMinutesMax, Math.max(cacheValidMinutesMin, Math.round(minutes)));
  };

  const formatCacheRemaining = (remainingMs) => {
    const totalSeconds = Math.max(0, Math.ceil(remainingMs / 1000));
    const minutes = Math.floor(totalSeconds / 60);
    const seconds = totalSeconds % 60;
    return `${minutes}:${String(seconds).padStart(2, "0")}`;
  };

  const cacheTimerState = (threadId, now = Date.now()) => {
    const anchor = threadId ? cacheAnchorByThread.get(threadId) : undefined;
    if (!anchor) return { kind: "pending" };
    if (anchor.status !== "ok") return { kind: "unknown" };
    const ttlMs = cacheValidMinutes * 60_000;
    const remainingMs = ttlMs - (now - anchor.at);
    if (remainingMs <= 0) return { kind: "expired" };
    const elapsedRatio = 1 - remainingMs / ttlMs;
    const tone = elapsedRatio >= cacheHotElapsedRatio ? "hot"
      : elapsedRatio >= cacheWarnElapsedRatio ? "warn" : "ok";
    return { kind: "live", remainingMs, tone };
  };

  // 官方账号鉴权显示官方账号邮箱，否则显示服务商名称；读不到时显示 —。
  const accountRowValue = () => {
    const official = typeof accountIdentity?.usesOfficialAccountAuth === "boolean"
      ? accountIdentity.usesOfficialAccountAuth
      : providerUsesOfficialAuth;
    if (official === true) {
      if (!accountIdentity) return "—";
      return accountIdentity.loggedIn ? accountIdentity.accountEmail || "—" : "未登录";
    }
    if (official === false) return accountIdentity?.providerName || providerId || "—";
    return "—";
  };

  // 每次实际改写文字或显隐都计数；render 据此判断浮层尺寸是否可能变化。
  let contentRevision = 0;

  const setText = (element, value) => {
    // 相同 textContent 仍会替换文本节点，触发其他页面观察器。
    if (element.textContent === value) return false;
    // 输入框所在区域内替换文本节点会引发样式重算，只改已有文本节点则不会。
    const node = element.firstChild;
    if (node?.nodeType === 3 && !node.nextSibling) node.nodeValue = value;
    else element.textContent = value;
    contentRevision += 1;
    return true;
  };

  const setValue = (target, key, value) => {
    if (target[key] !== value) target[key] = value;
  };

  const setAttribute = (element, name, value) => {
    if (element.getAttribute(name) !== value) element.setAttribute(name, value);
  };

  // 浏览器把颜色读回为 rgb()，按上次写入的值比较才能跳过重复写入。
  const setColor = (element, color) => {
    if (element.__codeyColor === color) return;
    element.__codeyColor = color;
    element.style.color = color;
  };

  const setHidden = (element, hidden) => {
    if (element.hidden === hidden) return;
    element.hidden = hidden;
    contentRevision += 1;
  };

  // 倒计时只写卡片里的一格，每秒更新，不重绘整条。
  const renderCacheRemaining = () => {
    clearTimeout(cacheTimer);
    cacheTimer = 0;
    const refs = statsElement?.__codeyCs;
    if (disposed || !refs) return;
    const usage = usageByThread.get(currentSessionId);
    const timer = cacheTimerState(currentSessionId);
    const field = refs.fields.cacheRemaining;
    const text = usage?.cacheHitRatePercent === undefined ? "—"
      : timer.kind === "live" ? formatCacheRemaining(timer.remainingMs)
        : timer.kind === "expired" ? "已过期"
          : timer.kind === "unknown" ? "未知" : "—";
    setText(field, text);
    setColor(field, text !== "—" && timer.kind === "live" ? toneColor(timer.tone) : "");
    // 页面隐藏时暂停；重新可见时由 visibilitychange 重算。
    if (timer.kind === "live" && usage?.cacheHitRatePercent !== undefined
      && document.visibilityState !== "hidden") {
      cacheTimer = setTimeout(renderCacheRemaining, 1000);
    }
  };

  const renderRequestRows = (refs, request) => {
    const output = request?.lastTokenUsage?.outputTokens;
    const span = request?.responseWindow;
    const seconds = Number.isFinite(span?.startedAt) && Number.isFinite(span?.endedAt)
      ? (span.endedAt - span.startedAt) / 1000
      : 0;
    const known = seconds > 0 && Number.isFinite(output);
    const rate = known ? output / seconds : 0;
    setText(refs.fields.requestSpeed, known ? formatRequestSpeed(rate) : "—");
    setText(refs.fields.requestDuration, known ? formatRequestDuration(seconds) : "—");
  };

  // 按当前档位写入三个入口的摘要文字：
  // full    `N 轮 · N 步 · 速度 tok/s`、`总量 tok · 缓存命中 N%`
  // compact 去掉轮数与总量的 tok 后缀
  // minimal 速度改为 /s，缓存命中去掉标签，会话入口只留上下文占用
  const syncSummaryText = (bar) => {
    const refs = bar?.__codeyCs;
    const data = refs?.summaryData;
    if (!data) return false;
    const full = currentDensity === "full";
    const minimal = currentDensity === "minimal";
    const changes = [
      setText(refs.speed, formatSummarySpeed(data, currentDensity)),
      setText(refs.activity, full ? `${data.turnText} 轮 · ${data.stepText} 步` : `${data.stepText} 步`),
      setText(refs.total, data.totalFormatted == null ? "—" : full ? `${data.totalFormatted} tok` : data.totalFormatted),
      setText(refs.cacheLabel, minimal ? "" : "缓存命中 "),
    ];
    const session = data.session;
    if (session) {
      const showCost = session.costText !== "" && !minimal;
      setHidden(refs.cost, !showCost);
      setHidden(refs.costSeparator, !showCost);
      changes.push(setText(refs.cost, showCost ? session.costText : ""));
      changes.push(setText(refs.contextSummary, minimal ? session.contextPercent || "—" : session.contextText));
    }
    return changes.includes(true);
  };

  const renderSessionCard = (refs, usage, anchor, request) => {
    const finite = value => Number.isFinite(value) && value >= 0;
    setText(refs.fields.account, accountRowValue());
    setText(refs.fields.startedAt, finite(request?.sessionStartedAt) ? formatDateTime(request.sessionStartedAt) : "—");
    setText(refs.fields.lastReplyAt, request ? formatDateTime(anchor.at) : "—");
    const contextKnown = usage?.contextUsedTokens !== undefined && usage.contextWindowTokens > 0;
    const contextPercent = contextKnown
      ? `${decimal((usage.contextUsedTokens / usage.contextWindowTokens) * 100, 1)}%` : "";
    setText(refs.fields.context, contextKnown
      ? `${contextPercent} (${formatTokenCount(usage.contextUsedTokens)}/${formatTokenCount(usage.contextWindowTokens)})`
      : "—");
    const contextText = contextKnown ? `${contextPercent} · ${formatTokenCount(usage.contextUsedTokens)}` : "—";
    const compaction = Number.isInteger(request?.compactionCount) && request.compactionCount >= 0
      ? String(request.compactionCount) : "—";
    setText(refs.fields.compactionCount, compaction);
    // 费用只来自用量通知里的费用字段，不按单价换算。
    const cost = usage?.totalCostUsd;
    const costKnown = cost !== undefined;
    setHidden(refs.rows.cost, !costKnown);
    setText(refs.fields.cost, costKnown ? `$${cost.toFixed(3)}` : "—");
    const costText = costKnown ? `≈$${cost.toFixed(2)}` : "";
    refs.summaryData.session = { costText, contextText, contextPercent };
    return { contextLabel: `上下文占用 ${contextKnown ? contextText : "未知"}`, cost: costText };
  };

  const render = (anchor) => {
    if (disposed) return;
    const bar = ensureBar(anchor);
    if (!bar) {
      syncHostObserver(null);
      barPositionedForHost = null;
      barGeometryDirty = true;
      // 输入框不可见（例如离开会话页）时，若旧宿主仍在隐藏会话里，显式
      // 隐藏状态条，避免恢复可见时短暂展示过期数据。
      if (statsElement) { setHidden(statsElement, true); setExpanded(false); }
      return;
    }
    const revision = contentRevision;
    setHidden(bar, false);
    const data = { ...stats };
    const sessionUsage = data.usageSource === "rollout" && data.usageScope === "session";
    const runtimeRequests = data.requestsScope === "runtime"
      || (data.usageSource == null && data.usageScope == null);
    const hasRuntimeRequest = runtimeRequests && (data.requests > 0 || data.inFlight > 0);
    const turn = typeof data.lastTurn?.id === "string" && data.lastTurn.id.trim()
      ? data.lastTurn : null;
    const running = turn?.status === "running";
    const stale = fetchAttempted && !lastFetchOk;
    if (!hasRuntimeRequest) {
      for (const key of ["requests", "inFlight", "model", "lastStatus", "updatedAtUnixMs"]) data[key] = null;
    }
    // 最近一轮由后端按用户 turn 归属聚合；不回退到会话累计或单次请求字段。
    for (const key of ["totalTokens", "inputTokens", "outputTokens", "cachedInputTokens", "cacheWriteInputTokens", "requests", "inFlight"]) {
      if (!Number.isSafeInteger(data[key]) || data[key] < 0) data[key] = null;
    }
    if (!Number.isSafeInteger(data.turnCount) || data.turnCount < 0) data.turnCount = null;
    const speedNum = formatSpeedNumber(running && stale ? null : turn?.averageOutputTokensPerSecond);
    const speedKnown = speedNum != null;
    const estimatedSpeed = turn?.speedIsEstimate === true;
    const speedPrefix = estimatedSpeed && speedKnown ? "≈" : "";
    // 卡片与标签始终用完整写法，摘要按档位缩短。
    const speedText = formatSummarySpeed({ speedNum, speedPrefix, running, stale }, "full");
    const coverageNote = ({
      recorded: "仅覆盖本轮可恢复且有有效计时的记录",
      partial: "本轮记录不完整，仅统计可恢复的部分",
    })[turn?.coverage] || "本轮统计范围未知，缺失值显示 —";
    const speedNote = running && stale ? "实时统计更新失败，恢复后继续显示本轮平均速度"
      : `本轮平均速度为本轮输出 Token ÷ 本轮各次模型请求用时之和，含等待首个 Token 的时间，不含工具调用用时；${coverageNote}${estimatedSpeed && speedKnown ? "；含生成中的 Token 估算" : ""}`;
    const rate = cacheRatePercent(data.inputTokens, data.cachedInputTokens) || "—";
    const refs = bar.__codeyCs;
    setValue(refs.speed, "title", speedNote);
    setText(refs["cache-rate"], rate);
    const totalFormatted = data.totalTokens == null ? null : formatTotalTokens(data.totalTokens);
    const finite = value => Number.isFinite(value) && value >= 0;
    const count = value => Number.isSafeInteger(value) && value >= 0 ? value.toLocaleString("zh-CN") : "—";
    const duration = (value) => {
      if (!finite(value)) return "—";
      const seconds = value / 1000;
      if (seconds < 60) return `${Number(seconds.toFixed(1))}秒`;
      return `${Math.floor(seconds / 60)}分 ${Math.floor(seconds % 60)}秒`;
    };
    refs.summaryData = {
      turnText: count(data.turnCount),
      stepText: count(turn?.stepCount),
      speedNum,
      speedPrefix,
      running,
      stale,
      totalFormatted,
      session: null,
    };
    const hasData = stats && (turn || hasRuntimeRequest || [data.turnCount, data.totalTokens, data.inputTokens, data.outputTokens].some(finite));
    const unknownUsage = data.usageSource === "unknown" || data.usageScope === "unknown";
    const scopeLabel = !stats || unknownUsage ? "统计范围未知" : sessionUsage ? "会话累计" : "本次运行";
    const state = !currentSessionId ? "waiting" : stale ? "stale" : !fetchAttempted ? "loading" : !hasData ? "empty" : "ok";
    const status = {
      waiting: "等待会话", loading: "读取统计中", stale: "统计暂不可用", empty: "暂无统计",
      ok: fetchInFlight ? "更新统计中" : running ? "本轮进行中" : turn?.status === "aborted" ? "本轮已中止" : (sessionUsage ? "历史统计" : "运行期统计"),
    }[state];
    setValue(bar.dataset, "status", status);
    // Token 数用紧凑写法（如 1.8M），悬停显示精确值。
    const setTokens = (element, value) => {
      setText(element, finite(value) ? formatTokenCount(value) : "—");
      setValue(element, "title", finite(value) ? `${count(value)} tok` : "");
    };
    const uncached = finite(data.inputTokens) && finite(data.cachedInputTokens) && data.cachedInputTokens <= data.inputTokens ? data.inputTokens - data.cachedInputTokens : null;
    setText(refs.fields.modelDuration, duration(turn?.modelDurationMs));
    setText(refs.fields.toolDuration, duration(turn?.toolDurationMs));
    setText(refs.fields.turnSpeed, speedText);
    setText(refs.fields.turnReasoning, finite(turn?.turnReasoningOutputTokens) ? formatTokenCount(turn.turnReasoningOutputTokens) : "—");
    setTokens(refs.fields.totalTokens, data.totalTokens);
    setText(refs.fields.sessionCacheRate, rate);
    setTokens(refs.fields.uncachedInputTokens, uncached);
    setTokens(refs.fields.cachedInputTokens, data.cachedInputTokens);
    setTokens(refs.fields.outputTokens, data.outputTokens);
    const usage = currentSessionId ? usageByThread.get(currentSessionId) : undefined;
    const anchorEntry = currentSessionId ? cacheAnchorByThread.get(currentSessionId) : undefined;
    const request = anchorEntry?.status === "ok" ? anchorEntry.request || {} : null;
    renderRequestRows(refs, request);
    const requestRate = usage?.cacheHitRatePercent;
    setText(refs.fields.requestCacheRate, requestRate === undefined ? "—" : `${decimal(requestRate, 1)}%`);
    // 新增输入为输入减缓存读取；缓存未知或大于输入时不推算，显示 —。
    const lastInput = usage?.lastInputTokens;
    const lastCached = usage?.lastCachedInputTokens;
    const lastUncached = lastInput !== undefined && lastCached !== undefined && lastCached <= lastInput
      ? lastInput - lastCached : undefined;
    const requestValues = [lastUncached, usage?.lastOutputTokens];
    setText(refs.fields.requestTokens, lastInput === undefined ? "—"
      : requestValues.map((value) => value === undefined ? "—" : formatTokenCount(value)).join(" / "));
    setValue(refs.fields.requestTokens, "title", lastInput === undefined ? ""
      : requestValues.map((value) => value === undefined ? "—" : count(value)).join(" / "));
    renderCacheRemaining();
    const session = renderSessionCard(refs, usage, anchorEntry, request);
    syncSummaryText(bar);
    setAttribute(refs.buttons.activity, "aria-label", `会话总轮数 ${count(data.turnCount)} 轮，最近一轮统计 ${count(turn?.stepCount)} 步，本轮平均速度 ${speedText}，${status}。${speedNote}。查看统计详情`);
    setAttribute(refs.buttons.tokens, "aria-label", `Token 用量，${scopeLabel} ${totalFormatted == null ? "—" : `${totalFormatted} tok`}，缓存命中 ${rate}，${status}。查看统计详情`);
    setAttribute(refs.buttons.session, "aria-label", `会话，${session.cost ? `费用估算 ${session.cost}，` : ""}${session.contextLabel}。查看会话详情`);
    setValue(bar.dataset, "running", running ? "true" : "false");
    setValue(bar.dataset, "codeyState", state);
    // 入口仍可能因侧栏或输入框布局变化而移动；位置和数据都不变时才跳过浮层测量。
    // 文字变化可能改变内容宽度，交给下一帧统一适配。
    if (contentRevision !== revision) requestFit();
    else if (fitPending) requestFrame();
    positionPanel(anchor, contentRevision === revision);
  };

  const isRecord = (value) =>
    Boolean(value) && typeof value === "object" && !Array.isArray(value);

  const isRpcManager = (value) =>
    typeof value === "function" && typeof value.subscribe === "function";

  const nonNegativeNumber = (value) =>
    typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : undefined;

  const pickNumber = (source, ...keys) => {
    if (!isRecord(source)) return undefined;
    for (const key of keys) {
      const value = nonNegativeNumber(source[key]);
      if (value !== undefined) return value;
    }
    return undefined;
  };

  const notificationRecord = (value) => {
    if (!isRecord(value)) return null;
    if (isRecord(value.notification)) return notificationRecord(value.notification);
    if (typeof value.method === "string") return value;
    if (
      isRecord(value.params)
      && (
        isRecord(value.params.tokenUsage)
        || isRecord(value.params.token_usage)
        || value.params.threadId
        || value.params.thread_id
        || value.params.conversationId
        || value.params.conversation_id
      )
    ) {
      return { method: tokenUsageNotificationMethod, params: value.params };
    }
    if (
      isRecord(value.tokenUsage)
      || isRecord(value.token_usage)
      || typeof value.threadId === "string"
      || typeof value.thread_id === "string"
      || typeof value.conversationId === "string"
      || typeof value.conversation_id === "string"
    ) {
      return { method: tokenUsageNotificationMethod, params: value };
    }
    return null;
  };

  const addBreakdown = (target, source) => {
    if (!isRecord(source)) return;
    for (const [camel, snake] of tokenUsageFields) {
      const value = pickNumber(source, camel, snake);
      if (value !== undefined) target[camel] = value;
    }
  };

  const observeTokenUsage = (value) => {
    const record = notificationRecord(value);
    if (!record || record.method !== tokenUsageNotificationMethod) return null;
    const params = record.params;
    if (!isRecord(params)) return null;
    const threadId = normalizeSessionId(
      [params.threadId, params.thread_id, params.conversationId, params.conversation_id]
        .find((id) => typeof id === "string" && id.trim()),
    );
    if (!threadId) return null;
    const tokenUsage = isRecord(params.tokenUsage) ? params.tokenUsage : params.token_usage;
    if (!isRecord(tokenUsage)) return null;
    const usage = {};
    addBreakdown(usage, isRecord(tokenUsage.total) ? tokenUsage.total : undefined);
    const last = isRecord(tokenUsage.last)
      ? tokenUsage.last
      : isRecord(tokenUsage.last_turn) ? tokenUsage.last_turn : undefined;
    const contextUsedTokens = pickNumber(last, "totalTokens", "total_tokens");
    const contextWindowTokens = pickNumber(tokenUsage, "modelContextWindow", "model_context_window");
    if (contextUsedTokens !== undefined && contextWindowTokens !== undefined && contextWindowTokens > 0) {
      usage.contextUsedTokens = contextUsedTokens;
      usage.contextWindowTokens = contextWindowTokens;
    }
    const inputTokens = pickNumber(last, "inputTokens", "input_tokens");
    const cachedInputTokens = pickNumber(last, "cachedInputTokens", "cached_input_tokens");
    if (inputTokens !== undefined && cachedInputTokens !== undefined && inputTokens > 0) {
      usage.cacheHitRatePercent = Math.min(100, (cachedInputTokens / inputTokens) * 100);
    }
    addBreakdown(usage, last);
    if (inputTokens !== undefined) {
      usage.lastInputTokens = inputTokens;
      usage.lastCachedInputTokens = cachedInputTokens;
      usage.lastOutputTokens = pickNumber(last, "outputTokens", "output_tokens");
      // 与会话记录的最近一次请求比对后才采用其时间。
      usage.lastRequest = {
        inputTokens,
        cachedInputTokens,
        outputTokens: usage.lastOutputTokens,
        threadTotalTokens: pickNumber(
          isRecord(tokenUsage.total) ? tokenUsage.total : tokenUsage.total_token_usage,
          "totalTokens",
          "total_tokens",
        ),
      };
    }
    if (Object.keys(usage).length === 0) return null;
    return { threadId, usage };
  };

  // 会话记录追上通知即可采用：同一次请求，或会话总量已超过通知（别处发起的一轮）。
  // 会话总量可能重置，只能证明“超前”，不能证明“相等”。
  const requestMatchesUsage = (request, usage) => {
    const expected = usage?.lastRequest;
    if (!expected) return true;
    const recorded = request?.lastTokenUsage || {};
    const sameRequest = ["inputTokens", "cachedInputTokens", "outputTokens"].every((key) => (
      expected[key] === undefined || recorded[key] === expected[key]
    ));
    const ahead = Number.isFinite(request?.threadTotalTokens)
      && expected.threadTotalTokens !== undefined
      && request.threadTotalTokens > expected.threadTotalTokens;
    return sameRequest || ahead;
  };

  // 每次读到统计都重新核对锚点；只有收到通知后才计重读次数，用尽后记为未知。
  const resolveCacheAnchor = (threadId, result) => {
    const ok = result?.status === "ok";
    if (ok && result.stats == null) {
      // 没有本地会话记录的会话重读也不会出现记录。
      cacheAnchorByThread.set(threadId, { status: "unknown", reason: "no-rollout" });
      anchorAttempts.delete(threadId);
      return;
    }
    const request = ok ? result.stats.lastModelRequest : null;
    if (
      request
      && Number.isFinite(request.requestedAt)
      && requestMatchesUsage(request, usageByThread.get(threadId))
    ) {
      cacheAnchorByThread.set(threadId, { status: "ok", at: request.requestedAt, request });
      anchorAttempts.delete(threadId);
      return;
    }
    if (!anchorAttempts.has(threadId)) return;
    const attempts = anchorAttempts.get(threadId) + 1;
    if (attempts < cacheAnchorMaxAttempts) {
      anchorAttempts.set(threadId, attempts);
      return;
    }
    anchorAttempts.delete(threadId);
    const reason = !ok ? "failed" : request ? "mismatch" : "no-usage";
    if (!ok) console.warn("[Codey] conversation stats cache anchor read failed", result?.message || "");
    cacheAnchorByThread.set(threadId, { status: "unknown", reason });
  };

  const schedulePoll = (delay) => {
    clearTimeout(pollTimer);
    pollTimer = 0;
    // 页面隐藏时不排下一轮轮询；visibilitychange 恢复可见后立即拉取。
    if (disposed || document.visibilityState === "hidden") return;
    pollTimer = setTimeout(poll, delay);
  };

  const pollInterval = () => {
    if (anchorAttempts.has(currentSessionId)) return cacheAnchorRetryMs;
    if (stats?.lastTurn?.status === "running" || stats?.inFlight > 0 || Date.now() < watchUntil) {
      return POLL_ACTIVE_MS;
    }
    return Math.min(POLL_IDLE_MAX_MS, POLL_IDLE_MS * 2 ** Math.min(idleStreak, 2));
  };

  // 页面重新可见、获得焦点或用户发送消息时，空闲退避作废并尽快刷新。
  const wake = (delay = 0, watch = false) => {
    invalidateContext();
    idleStreak = 0;
    if (watch) watchUntil = Date.now() + SUBMIT_WATCH_MS;
    schedulePoll(delay);
  };

  const applyTokenUsage = (message) => {
    if (disposed) return false;
    const observed = observeTokenUsage(message);
    if (!observed) return false;
    usageByThread.set(observed.threadId, observed.usage);
    anchorAttempts.set(observed.threadId, 0);
    if (observed.threadId === currentSessionId) schedulePoll(0);
    render();
    return true;
  };

  const bindNotificationCallback = (target, callback) => {
    const add = target.addNotificationCallback.bind(target);
    const unsubscribers = [];
    const tryAdd = (...args) => {
      try {
        const unsubscribe = add(...args);
        if (typeof unsubscribe === "function") unsubscribers.push(unsubscribe);
        return typeof unsubscribe === "function";
      } catch {
        return false;
      }
    };
    if (!tryAdd(tokenUsageNotificationMethod, callback)) {
      tryAdd(tokenUsageNotificationMethods, callback);
    }
    if (!unsubscribers.length) tryAdd(callback);
    if (!unsubscribers.length) return null;
    return () => {
      for (const unsubscribe of unsubscribers) unsubscribe();
    };
  };

  const notificationTargetFromValue = (value) => {
    if (isRpcManager(value)) return value;
    if (isRecord(value) && typeof value.addNotificationCallback === "function") return value;
    return isRecord(value?.requestClient)
      && typeof value.requestClient.addNotificationCallback === "function"
      ? value.requestClient
      : null;
  };

  const collectManagerNotificationTargets = (controller) => {
    if (controller?.kind !== "manager") return [];
    const manager = controller.manager;
    if (isRpcManager(manager)) return [manager];
    if (!isRecord(manager)) return [];
    const targets = [];
    const add = (candidate) => {
      const target = notificationTargetFromValue(candidate);
      if (target && !targets.includes(target)) targets.push(target);
    };
    add(manager);
    add(manager.requestClient);
    return targets;
  };

  const reactFiberFromNode = (node) => {
    if (!node) return null;
    const name = Object.getOwnPropertyNames(node).find((key) => (
      key.startsWith("__reactFiber$") || key.startsWith("__reactInternalInstance$")
    ));
    if (!name) return null;
    const fiber = Object.getOwnPropertyDescriptor(node, name)?.value;
    return fiber && (typeof fiber === "object" || typeof fiber === "function") ? fiber : null;
  };

  const findComposerFiber = (element) => {
    if (!element) return null;
    const descendants = typeof element.querySelectorAll === "function"
      ? [element, ...element.querySelectorAll("*")]
      : [element];
    for (const node of descendants) {
      const fiber = reactFiberFromNode(node);
      if (fiber) return fiber;
    }
    for (let ancestor = element.parentElement; ancestor; ancestor = ancestor.parentElement) {
      const fiber = reactFiberFromNode(ancestor);
      if (fiber) return fiber;
    }
    return null;
  };

  const collectFiberNotificationTargets = (element) => {
    const targets = [];
    let fiber = findComposerFiber(element);
    for (let depth = 0; fiber && depth < 200; depth += 1) {
      let hook = fiber.memoizedState;
      for (let hookIndex = 0; hook && hookIndex < 100; hookIndex += 1) {
        const target = notificationTargetFromValue(isRecord(hook) ? hook.memoizedState : null);
        if (target && !targets.includes(target)) targets.push(target);
        hook = isRecord(hook) && isRecord(hook.next) ? hook.next : null;
      }
      const parent = fiber.return;
      fiber = parent && (typeof parent === "object" || typeof parent === "function") ? parent : null;
    }
    return targets;
  };

  const bindRpcNotifications = async (target) => {
    const hostRequest = target.getHostId();
    let hostId;
    try {
      hostId = await withTimeout(hostRequest, 8_000, "读取用量订阅主机超时");
    } finally {
      hostRequest?.[Symbol.dispose]?.();
    }
    let stopped = disposed;
    let lease = null;
    let request = null;
    const release = () => {
      stopped = true;
      const resources = [lease, request];
      lease = null;
      request = null;
      for (const resource of resources) resource?.[Symbol.dispose]?.();
    };
    const onBroken = () => {
      if (stopped) return;
      release();
      boundNotificationTargets.delete(target);
      managerNotificationTargets.delete(target);
      sessionManagerBound = false;
      if (window.__codeyCodexSessionController?.manager === target) {
        window.__codeyCodexSessionController = null;
      }
      usageError = "用量订阅连接已断开";
      schedulePoll(0);
    };
    if (stopped) return null;
    try {
      request = target.subscribe({
        type: "notification",
        key: { hostId },
        methods: tokenUsageNotificationMethod,
        listener: (message) => { if (!stopped) applyTokenUsage(message); },
      });
      request.onRpcBroken?.(onBroken);
      await withTimeout(Promise.resolve(request).then((value) => {
        lease = value;
        if (stopped || disposed) release();
      }), 8_000, "订阅对话用量超时");
      if (stopped || disposed) return null;
      lease.onRpcBroken?.(onBroken);
      return stopped ? null : release;
    } catch (error) {
      release();
      throw error;
    }
  };

  const readStoredUsage = async (manager, threadId) => {
    if (!isRpcManager(manager)) {
      return (await manager.getConversation(threadId))?.latestTokenUsageInfo;
    }
    // RPC 属性管线只读取用量，不读取对话内容。
    const conversation = manager.getConversation(threadId);
    const usage = conversation.latestTokenUsageInfo;
    try {
      return await withTimeout(usage, 8_000, "读取历史对话用量超时");
    } finally {
      usage?.[Symbol.dispose]?.();
      conversation?.[Symbol.dispose]?.();
    }
  };

  // 进入会话时读取已保存的用量，历史会话不必等新通知就有上下文和费用。
  const refreshStoredUsage = (manager) => {
    const threadId = currentSessionId;
    if (!threadId || typeof manager?.getConversation !== "function") {
      usageSelection = null;
      return;
    }
    if (usageSelection?.threadId === threadId && usageSelection.manager === manager) return;
    const selection = { manager, threadId };
    usageSelection = selection;
    const previousUsage = usageByThread.get(threadId);
    void readStoredUsage(manager, threadId).then((tokenUsage) => {
      if (disposed || usageSelection !== selection) return;
      const message = { method: tokenUsageNotificationMethod, params: { threadId, tokenUsage } };
      const stored = tokenUsage ? observeTokenUsage(message) : null;
      storedUsageRead = stored ? "ok" : "empty";
      if (usageByThread.get(threadId) === previousUsage && stored) {
        usageError = null;
        applyTokenUsage(message);
      }
    }).catch((error) => {
      storedUsageRead = "failed";
      if (usageSelection === selection) usageError = "读取历史对话用量失败";
      console.warn("[Codey] conversation stats stored usage read failed", error);
    });
  };

  const bindNotificationTargets = async (targets) => {
    for (const target of targets) {
      if (boundNotificationTargets.has(target)) continue;
      const unsubscribe = isRpcManager(target)
        ? await bindRpcNotifications(target)
        : bindNotificationCallback(target, (message) => applyTokenUsage(message));
      if (!unsubscribe) continue;
      if (disposed) { unsubscribe(); continue; }
      boundNotificationTargets.set(target, unsubscribe);
      usageError = null;
    }
  };

  const releaseNotifications = () => {
    for (const unsubscribe of boundNotificationTargets.values()) unsubscribe();
    boundNotificationTargets.clear();
    managerNotificationTargets.clear();
    sessionManagerBound = false;
  };

  // composer 重建后旧 requestClient 不再出现，释放它们的订阅，保留会话管理器的共享订阅。
  const releaseStaleFiberTargets = (fiberTargets) => {
    for (const [target, unsubscribe] of [...boundNotificationTargets]) {
      if (managerNotificationTargets.has(target) || fiberTargets.includes(target)) continue;
      boundNotificationTargets.delete(target);
      unsubscribe();
    }
  };

  const collectPendingNotificationTargets = (controller, fiberTargets) => {
    const seen = new Set(boundNotificationTargets.keys());
    const targets = [];
    const addTarget = (target) => {
      if (!target || seen.has(target)) return;
      seen.add(target);
      targets.push(target);
    };
    const managerTargets = sessionManagerBound ? [] : collectManagerNotificationTargets(controller);
    for (const target of managerTargets) addTarget(target);
    for (const target of fiberTargets) addTarget(target);
    return { managerTargets, targets };
  };

  // 每次轮询都补订阅：会话管理器和 composer 的 requestClient 可能晚于脚本出现。
  const subscribeNotifications = (input) => {
    if (disposed) return null;
    if (notificationSubscribePromise) return notificationSubscribePromise;
    notificationSubscribePromise = (async () => {
      try {
        if (typeof window.__codeyLoadSessionTools === "function") {
          await window.__codeyLoadSessionTools();
        }
        let controller = null;
        let controllerError = "";
        if (typeof window.__codeyLoadCodexSessionController === "function") {
          try {
            controller = await window.__codeyLoadCodexSessionController();
          } catch (error) {
            controller = null;
            controllerError = String(error?.message || error || "");
          }
        }
        if (disposed) return;
        const fiberTargets = collectFiberNotificationTargets(input);
        releaseStaleFiberTargets(fiberTargets);
        const { managerTargets, targets } = collectPendingNotificationTargets(controller, fiberTargets);
        await bindNotificationTargets(targets);
        for (const target of managerTargets) {
          if (boundNotificationTargets.has(target)) managerNotificationTargets.add(target);
        }
        if (!boundNotificationTargets.size) {
          usageError = controllerError
            ? `未取得 Codex 会话管理器：${controllerError}`
            : "未找到对话用量通知入口";
        }
        if (managerTargets.some((target) => boundNotificationTargets.has(target))) {
          sessionManagerBound = true;
        }
        if (!disposed && controller?.kind === "manager") refreshStoredUsage(controller.manager);
      } finally {
        notificationSubscribePromise = null;
      }
    })().catch((error) => {
      usageError = "订阅对话用量失败";
      notificationSubscribePromise = null;
      console.warn("[Codey] conversation stats usage subscribe failed", error);
    });
    return notificationSubscribePromise;
  };

  const applyProviderSnapshot = (snapshot) => {
    const nextId = snapshot?.id;
    const nextProvider = typeof nextId === "string" && nextId.trim() ? nextId.trim() : "";
    if (!nextProvider) return;
    providerId = nextProvider;
    if (typeof snapshot.usesOfficialAccountAuth === "boolean") {
      providerUsesOfficialAuth = snapshot.usesOfficialAccountAuth;
    }
  };

  const textOrNull = (value) => (typeof value === "string" && value.trim() ? value.trim() : null);

  const loadAccountIdentity = async () => {
    try {
      const identity = await callBridge(accountIdentityPath);
      if (identity?.status !== "ok") throw new Error(identity?.message || "读取官方账号失败");
      accountIdentity = {
        loggedIn: identity.loggedIn === true,
        accountEmail: textOrNull(identity.accountEmail),
        providerName: textOrNull(identity.providerName),
        usesOfficialAccountAuth: typeof identity.usesOfficialAccountAuth === "boolean"
          ? identity.usesOfficialAccountAuth : null,
      };
    } catch (error) {
      // 账号行改用设置中的服务商信息，读不到时显示 —。
      accountIdentity = null;
      console.warn("[Codey] conversation stats account read failed", error);
    }
    render();
  };

  const loadSettings = async () => {
    try {
      const settings = await callBridge(settingsPath);
      applyProviderSnapshot(settings?.currentProviderSnapshot);
      cacheValidMinutes = normalizeCacheValidMinutes(settings?.cacheValidMinutes);
    } catch (error) {
      console.warn("[Codey] conversation stats settings read failed", error);
    }
    render();
  };

  const poll = async () => {
    if (disposed) return;
    if (document.visibilityState === "hidden") return;
    const { anchor, sessionId } = resolveSessionContext();
    if (sessionId !== currentSessionId) {
      switchSession(sessionId, anchor);
    }
    // 锚点缓存仍有效时直接复用已确认的输入框，避免每次轮询重新测量布局。
    void subscribeNotifications(
      cachedAnchorStillValid(anchor) ? anchor.__codeyVisibleComposerInput : visibleComposerInput(anchor),
    );
    if (!currentSessionId) {
      schedulePoll(POLL_IDLE_MS);
      return;
    }
    if (!fetchInFlight) {
      fetchInFlight = true;
      // 保留旧文本的短暂窗口内不重绘，由首包返回或定时器统一刷新。
      if (!clearTimer) render(anchor);
      const requestSessionId = currentSessionId;
      const requestGeneration = sessionGeneration;
      let completedContext = null;
      try {
        const result = await callBridge("/session/stats", { sessionId: requestSessionId });
        if (disposed) return;
        completedContext = resolveSessionContext();
        if (requestGeneration !== sessionGeneration || completedContext.sessionId !== requestSessionId) return;
        fetchAttempted = true;
        lastResult = result ?? null;
        if (result?.status === "ok") {
          lastFetchOk = true;
          stats = result.stats ?? null;
          const statsKey = JSON.stringify(stats);
          idleStreak = statsKey === lastStatsKey ? idleStreak + 1 : 0;
          lastStatsKey = statsKey;
        } else {
          lastFetchOk = false;
          idleStreak = 0;
        }
        resolveCacheAnchor(requestSessionId, result);
      } catch (error) {
        if (!disposed) completedContext = resolveSessionContext();
        if (!disposed && requestGeneration === sessionGeneration && completedContext.sessionId === requestSessionId) {
          fetchAttempted = true;
          lastFetchOk = false;
          idleStreak = 0;
          resolveCacheAnchor(requestSessionId, { status: "failed", message: String(error?.message || error) });
        }
      } finally {
        fetchInFlight = false;
        if (!disposed) {
          completedContext ||= resolveSessionContext();
          schedulePoll(requestGeneration !== sessionGeneration || completedContext.sessionId !== requestSessionId ? 0 : pollInterval());
        }
      }
      render(completedContext?.anchor);
      return;
    }
    schedulePoll(pollInterval());
  };

  const scheduleRescan = () => {
    if (disposed) return;
    invalidateContext();
    if (rescanTimer) return;
    rescanTimer = setTimeout(() => {
      rescanTimer = 0;
      const { anchor, sessionId } = resolveSessionContext(true);
      if (sessionId !== currentSessionId) {
        switchSession(sessionId, anchor);
        // 会话切换立即拉取，不等下一轮轮询。
        if (currentSessionId) schedulePoll(0);
        return;
      }
      render(anchor);
    }, RESCAN_DEBOUNCE_MS);
  };

  const mutationHandler = (mutations) => {
    for (const mutation of mutations || []) {
      if (mutation.type === "attributes") {
        const target = mutation.target;
        if (!(target instanceof HTMLElement)) continue;
        if (containsStats(target)) continue;
        const visibilityChanged = (
          mutation.attributeName === "hidden"
          || mutation.attributeName === "aria-hidden"
        );
        if (visibilityChanged) {
          if (target.closest?.(conversationTurnSelector)) continue;
          const host = composerHost?.isConnected ? composerHost : null;
          const touchesComposer = (
            (host && (target === host || host.contains(target) || target.contains(host)))
            || target.matches?.(composerInputSelector)
            || target.querySelector?.(composerInputSelector)
          );
          if (!touchesComposer) continue;
        }
        if (contextAttributes.includes(mutation.attributeName)) {
          scheduleRescan();
          return;
        }
        continue;
      }
      const target = mutation.target;
      if (containsStats(target)) continue;
      // 已挂载的对话轮次是消息内容；会话和输入框标记都在轮次之外，
      // 流式输出新增的节点无需逐个做选择器查询。
      if (
        target instanceof HTMLElement
        && target.closest?.(conversationTurnSelector)
      ) continue;
      const nodes = [...(mutation.addedNodes || []), ...(mutation.removedNodes || [])];
      for (const node of nodes) {
        if (!(node instanceof HTMLElement)) continue;
        if (node.id === overlayId) { scheduleRescan(); continue; }
        if (node.closest?.(`#${overlayId}`)) continue;
        if (node.id === barId || node.closest?.(`#${barId}`) || node.querySelector?.(`#${barId}`)) {
          // 状态条自身被移除时也要尽快重挂。
          if (node.id === barId || node.querySelector?.(`#${barId}`)) scheduleRescan();
          continue;
        }
        // 会话标记、活动侧栏项和输入框变化一律重扫，代价只是一次 debounce 查询。
        if (node.matches?.(rescanNodeSelector) || node.querySelector?.(rescanNodeSelector)) {
          scheduleRescan();
          return;
        }
      }
    }
  };

  const bootstrap = () => {
    ensureStyle();
    render();
    const options = {
      attributes: true,
      attributeFilter: contextAttributes,
      childList: true,
      subtree: true,
    };
    const dispatcher = window.__codeyMutationDispatcher;
    if (typeof dispatcher?.subscribe === "function") {
      const unsubscribe = dispatcher.subscribe(mutationHandler, options);
      if (dispatcher.snapshot?.().observerInstalled) {
        window.__codeyConversationStatsObserver = { disconnect: unsubscribe };
      } else {
        unsubscribe?.();
      }
    }
    if (!window.__codeyConversationStatsObserver) {
      const observer = new MutationObserver(mutationHandler);
      observer.observe(document.documentElement, options);
      window.__codeyConversationStatsObserver = observer;
    }
    listen(document, "visibilitychange", () => {
      if (document.visibilityState === "hidden") {
        clearTimeout(cacheTimer);
        cacheTimer = 0;
        schedulePoll(0);
        return;
      }
      renderCacheRemaining();
      wake();
    });
    listen(window, "focus", () => {
      if (usageError) usageSelection = null;
      wake();
      void loadAccountIdentity();
    });
    listen(window, "pageshow", () => wake());
    listen(window, configChangedEvent, (event) => {
      const nextMinutes = event?.detail?.config?.cacheValidMinutes;
      if (nextMinutes !== undefined) cacheValidMinutes = normalizeCacheValidMinutes(nextMinutes);
      applyProviderSnapshot(event?.detail?.currentProviderSnapshot);
      render();
      void loadSettings();
      void loadAccountIdentity();
    });
    // 发送入口只看当前输入卡片：Enter 提交或点击卡片内按钮。误判只多一次轮询。
    const activeComposerHost = () => !statsElement?.hidden && composerHost?.isConnected ? composerHost : null;
    const inComposer = (target) => Boolean(target && !containsStats(target) && activeComposerHost()?.contains(target));
    listen(document, "keydown", (event) => {
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing && event.keyCode !== 229 && inComposer(event.target)) {
        wake(SUBMIT_POLL_DELAY_MS, true);
      }
    }, true);
    listen(document, "click", (event) => {
      if (inComposer(event.target) && event.target.closest?.("button")) wake(SUBMIT_POLL_DELAY_MS, true);
    }, true);
    listen(window, "resize", schedulePanelPosition);
    listen(document, "scroll", schedulePanelPosition, true);
    listen(document, "pointerdown", (event) => {
      if (statsElement && !containsStats(event.target)) setExpanded(false);
    });
    listen(document, "keydown", (event) => {
      if (event.key !== "Escape" || !statsElement?.__codeyCs?.active) return;
      const focusedInside = containsStats(document.activeElement);
      setExpanded(false, focusedInside);
      if (focusedInside) { event.preventDefault(); event.stopPropagation(); }
    });
    void loadSettings();
    void loadAccountIdentity();
    schedulePoll(0);
    window[PROBE_KEY] = {
      installed: true,
      version: VERSION,
      snapshot: () => {
        const anchor = cacheAnchorByThread.get(currentSessionId);
        return {
          sessionId: currentSessionId,
          anchorFound: Boolean(findVisibleComposerAnchor()),
          mounted: statsElement?.isConnected === true,
          hidden: statsElement?.hidden !== false,
          density: currentDensity,
          stats,
          lastFetchOk,
          lastResult,
          subscribed: boundNotificationTargets.size > 0,
          usageError,
          storedUsageRead,
          hasUsage: usageByThread.has(currentSessionId),
          cacheAnchor: !anchor ? "" : anchor.status === "ok" ? "ok" : `unknown:${anchor.reason}`,
        };
      },
      refresh: () => wake(),
      applyNotification: (message) => applyTokenUsage(message),
      dispose: () => {
        if (disposed) return;
        disposed = true;
        sessionGeneration += 1;
        clearTimeout(pollTimer);
        clearTimeout(rescanTimer);
        clearTimeout(cacheTimer);
        clearTimeout(clearTimer);
        if (positionFrame) window.cancelAnimationFrame(positionFrame);
        positionFrame = 0;
        resizePending = false;
        fitPending = false;
        setExpanded(false);
        hostResizeObserver?.disconnect?.();
        hostResizeObserver = null;
        observedHost = null;
        releaseNotifications();
        window.__codeyConversationStatsObserver?.disconnect?.();
        delete window.__codeyConversationStatsObserver;
        listeners.splice(0).forEach(remove => remove());
        statsElement?.__codeyCs?.overlay.remove();
        statsElement?.remove();
        composerHost = null;
        barPositionedForHost = null;
        barGeometryDirty = true;
        cachedAnchor = null;
        contextDirty = true;
        document.getElementById(styleId)?.remove();
        window[PROBE_KEY].installed = false;
      },
    };
  };

  try {
    bootstrap();
  } catch (error) {
    // 同步引导失败不置 installed，CDP 会按 probe 重新注入。
    console.warn("[Codey] conversation stats bootstrap failed", error);
  }
})();
