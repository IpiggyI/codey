import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

import { FakeElementCore } from "./helpers/fake-element.mjs";

const source = readFileSync(new URL("../public/renderer-inject.js", import.meta.url), "utf8");
const bridgeSource = readFileSync(new URL("../public/codey-bridge.js", import.meta.url), "utf8");

const runRenderer = (sandbox) => {
  const context = vm.createContext(sandbox);
  vm.runInContext(bridgeSource, context);
  vm.runInContext(source, context);
};

// Boots the renderer with a controllable scan timer. When subscribers are
// requested, the bridge's dispatcher is replaced so a test can drive the
// bootstrap handler directly, the way a real MutationObserver would.
const runRendererInShell = ({ document, subscribers = null, timers, window, IntersectionObserver }) => {
  const context = vm.createContext({
    console, document, HTMLElement: FakeElement, IntersectionObserver, location: { pathname: "/", search: "" },
    MutationObserver: class { disconnect() {} observe() {} }, URLSearchParams, window,
  });
  vm.runInContext(bridgeSource, context);
  if (subscribers) {
    window.__codeyMutationDispatcher = {
      snapshot: () => ({ observerInstalled: true }),
      subscribe: (handler, options) => {
        subscribers.push({ handler, options });
        return () => {};
      },
    };
  }
  vm.runInContext(source, context);
  timers.clear();
};

class FakeElement extends FakeElementCore {
  constructor(tagName = "div", { visible = true, right = 100, width = right, height = 46, top = 0 } = {}) {
    super(tagName);
    this.right = right;
    this.width = width;
    this.height = height;
    this.top = top;
    this.visible = visible;
    this.rectReads = 0;
  }

  insertBefore(child, before) {
    child.remove();
    const index = this.children.indexOf(before);
    assert.notEqual(index, -1);
    child.parentElement = this;
    child.isConnected = true;
    this.children.splice(index, 0, child);
    return child;
  }

  closest() {
    return null;
  }

  getBoundingClientRect() {
    this.rectReads += 1;
    return this.visible
      ? {
          bottom: this.top + this.height,
          height: this.height,
          left: this.right - this.width,
          right: this.right,
          top: this.top,
          width: this.width,
        }
      : { bottom: 0, height: 0, left: 0, right: 0, top: 0, width: 0 };
  }

  get firstElementChild() {
    return this.children[0] || null;
  }

  getClientRects() {
    return this.visible ? [this.getBoundingClientRect()] : [];
  }

  querySelector() {
    return super.querySelector(...arguments);
  }

  querySelectorAll(selector) {
    return super.querySelectorAll(selector);
  }

  matches(selector) {
    return selector
      .split(",")
      .some((part) => super.matches(part.trim()));
  }

  closest(selector) {
    return super.closest(selector);
  }
}

const createStartupUpdateFixture = (bridge) => {
  const footer = createSidebarFooterFixture();
  const { documentElement, footerSlot } = footer;
  const elementsById = new Map();
  let nextTimerId = 1;
  let clock = Date.now();
  const timers = [];
  const events = [];
  const alerts = [];
  const documentListeners = new Map();
  const activeTimers = () => timers.filter((timer) => !timer.cleared);
  const visibleButton = () =>
    elementsById.get("codey-settings-button") || null;
  // 注入可控时钟：健康检查按耗时判断超时是否来自页面主线程卡顿。
  class FixtureDate extends Date {
    constructor(...args) {
      super(...(args.length > 0 ? args : [clock]));
    }

    static now() {
      return clock;
    }
  }
  const document = {
    body: new FakeElement("body"),
    documentElement,
    visibilityState: "visible",
    addEventListener(type, handler) {
      const handlers = documentListeners.get(type) || [];
      handlers.push(handler);
      documentListeners.set(type, handlers);
    },
    createElement: (tagName) => {
      const element = new FakeElement(tagName);
      let id = element.id;
      Object.defineProperty(element, "id", {
        configurable: true,
        get: () => id,
        set: (value) => {
          id = String(value);
          if (id) elementsById.set(id, element);
        },
      });
      const originalSetAttribute = element.setAttribute.bind(element);
      element.setAttribute = (name, value) => {
        originalSetAttribute(name, value);
        if (name === "id") elementsById.set(String(value), element);
      };
      return element;
    },
    getElementById: (id) => {
      const element = id === "codey-settings-button"
        ? visibleButton()
        : elementsById.get(id);
      return element?.isConnected ? element : null;
    },
    querySelector: (selector) => documentElement.querySelector(selector),
    querySelectorAll: (selector) => documentElement.querySelectorAll(selector),
  };
  const window = {
    __codexSessionDeleteBridge: async (path, payload, options) => {
      if (path === "/internal/codey/session-tools/load") {
        window.__codeySessionToolsInjectLoaded = true;
        return { status: "ok" };
      }
      return bridge(path, payload, options);
    },
    addEventListener() {},
    alert(message) {
      alerts.push(String(message));
    },
    clearTimeout(id) {
      const timer = timers.find((entry) => entry.id === id);
      if (timer) timer.cleared = true;
    },
    dispatchEvent(event) {
      events.push(event);
      return true;
    },
    getComputedStyle: (element) => ({
      display: "flex",
      visibility: "visible",
      position: element === footerSlot ? "relative" : "static",
      bottom: "auto",
      flexShrink: element === footerSlot ? "0" : "1",
    }),
    innerWidth: 1200,
    localStorage: { getItem: () => null, key: () => null, length: 0, setItem() {} },
    requestIdleCallback(callback, options = {}) {
      const timer = {
        id: nextTimerId,
        callback,
        delay: options.timeout ?? 0,
        cleared: false,
        idle: true,
      };
      nextTimerId += 1;
      timers.push(timer);
      return timer.id;
    },
    setTimeout(callback, delay) {
      const timer = { id: nextTimerId, callback, delay, cleared: false };
      nextTimerId += 1;
      timers.push(timer);
      return timer.id;
    },
  };
  window.window = window;

  runRenderer({
    console,
    CustomEvent: class {
      constructor(type, init = {}) {
        this.type = type;
        this.detail = init.detail;
      }
    },
    Date: FixtureDate,
    document,
    HTMLElement: FakeElement,
    location: { pathname: "/", search: "" },
    MutationObserver: class {
      disconnect() {}
      observe() {}
    },
    URLSearchParams,
    window,
  });

  return {
    activeTimers,
    advanceClock(milliseconds) {
      clock += milliseconds;
    },
    alerts,
    document,
    dispatchDocumentEvent(type) {
      for (const handler of documentListeners.get(type) || []) {
        handler({ type });
      }
    },
    elementsById,
    events,
    timers,
    window,
  };
};

test("legacy update payloads do not show a red-dot or schedule update checks", async () => {
  const bridgeCalls = [];
  const fixture = createStartupUpdateFixture(async (path, payload) => {
    bridgeCalls.push({ path, payload });
    if (path === "/backend/status") {
      return {
        status: "ok",
        availableUpdate: {
          currentVersion: "0.3.9",
          latestVersion: "0.4.0",
          updateAvailable: true,
          selectedAsset: { fileName: "Codey-0.4.0.zip" },
        },
      };
    }
    if (path === "/backend/health") return { status: "ok" };
    if (path === "/api/check_for_updates") {
      throw new Error("update check must stay unreachable");
    }
    throw new Error(`unexpected bridge path: ${path}`);
  });

  await new Promise((resolve) => setImmediate(resolve));

  const button = fixture.document.getElementById("codey-settings-button");
  assert.ok(button);
  assert.equal(button.getAttribute("data-codey-update-available"), null);
  assert.equal(button.getAttribute("aria-label"), "打开 Codey 配置");
  assert.equal(fixture.window.__codeyUpdateAvailability, undefined);
  assert.equal(
    fixture.events.some((event) => event.type === "codey-update-availability-changed"),
    false,
  );
  assert.equal(fixture.document.getElementById("codey-update-check-status"), null);
  assert.equal(fixture.document.getElementById("codey-update-dialog"), null);
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 30 * 60 * 1000),
    false,
  );
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 10_000),
    false,
  );
  assert.equal(
    bridgeCalls.some(({ path }) => path === "/api/check_for_updates"),
    false,
  );
  const actionLabels = [button.getAttribute("aria-label"), button.title].filter(Boolean);
  assert.equal(actionLabels.some((label) => /检查更新|下载更新|安装更新|可用更新/.test(label)), false);
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 30_000),
    true,
  );
});

test("a hung backend does not fall back to a periodic update check", async () => {
  const fixture = createStartupUpdateFixture(
    async () => new Promise(() => {}),
  );

  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 10_000),
    false,
  );
  assert.equal(fixture.document.getElementById("codey-update-check-status"), null);
  assert.equal(fixture.document.getElementById("codey-update-dialog"), null);
  assert.equal(fixture.window.__codeyUpdateAvailability, undefined);
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 30 * 60 * 1000),
    false,
  );
});


test("marks the Codey icon unavailable after consecutive hung health checks and recovers", async () => {
  let healthMode = "hang";
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") {
      return { status: "ok", availableUpdate: null };
    }
    if (path === "/backend/health") {
      return healthMode === "healthy"
        ? { status: "ok" }
        : new Promise(() => {});
    }
    throw new Error(`unexpected bridge path: ${path}`);
  });

  const fireLatestHealthTimeout = () => {
    const timer = fixture.activeTimers()
      .filter((candidate) => candidate.delay === 3_250)
      .at(-1);
    assert.ok(timer, "health timeout should be armed");
    timer.cleared = true;
    timer.callback();
  };

  fireLatestHealthTimeout();
  await new Promise((resolve) => setImmediate(resolve));

  const button = fixture.document.getElementById("codey-settings-button");
  assert.ok(button);
  assert.equal(button.getAttribute("data-codey-runtime-state"), "checking");

  const retryTimer = fixture.activeTimers().find(
    (candidate) => candidate.delay === 1_000,
  );
  assert.ok(retryTimer, "first health failure should retry after one second");
  retryTimer.cleared = true;
  retryTimer.callback();
  fireLatestHealthTimeout();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(button.getAttribute("data-codey-runtime-state"), "unavailable");
  assert.match(button.getAttribute("aria-label"), /Codey 进程异常或连接中断/);
  assert.match(button.title, /Codey 后端未响应/);
  assert.ok(
    fixture.activeTimers().some((candidate) => candidate.delay === 5_000),
    "an unavailable backend should be rechecked quickly",
  );
  button.dispatchEvent({
    type: "click",
    preventDefault() {},
    stopPropagation() {},
  });
  // 点击先当场复查，复查仍超时才提示。
  assert.deepEqual(fixture.alerts, []);
  fireLatestHealthTimeout();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(fixture.alerts, [
    "Codey 进程异常或已退出，当前配置面板无法连接。请退出 Codex 后重新启动 Codey。",
  ]);

  healthMode = "healthy";
  await fixture.window.__codeyRefreshRuntimeHealth();

  assert.equal(button.getAttribute("data-codey-runtime-state"), "healthy");
  assert.equal(button.getAttribute("aria-label"), "打开 Codey 配置");
  assert.equal(button.title, "打开 Codey 配置");
  assert.equal(fixture.window.__codeyRuntimeHealth.consecutiveFailures, 0);
});

test("opens settings instead of warning when a stale unavailable state has recovered", async () => {
  let healthy = false;
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") return { status: "ok", availableUpdate: null };
    if (path === "/backend/health") {
      return healthy ? { status: "ok" } : { status: "failed", code: "bridge_unavailable" };
    }
    throw new Error(`unexpected bridge path: ${path}`);
  });
  await new Promise((resolve) => setImmediate(resolve));
  const button = fixture.document.getElementById("codey-settings-button");
  assert.equal(button.getAttribute("data-codey-runtime-state"), "unavailable");

  let toggles = 0;
  fixture.window.__codeySettingsOverlay = { toggle: () => { toggles += 1; } };
  healthy = true;
  button.dispatchEvent({ type: "click", preventDefault() {}, stopPropagation() {} });
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(fixture.alerts, []);
  assert.equal(toggles, 1);
  assert.equal(button.getAttribute("data-codey-runtime-state"), "healthy");
});

test("does not count bridge rebuilds or renderer stalls as backend failures", async () => {
  let healthResult = { status: "failed", code: "bridge_reinstalled" };
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") return { status: "ok", availableUpdate: null };
    if (path === "/backend/health") return healthResult;
    throw new Error(`unexpected bridge path: ${path}`);
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(fixture.window.__codeyRuntimeHealth?.consecutiveFailures ?? 0, 0);

  // 主线程卡住时超时回调远晚于预算才触发，同样不能据此判定后端中断。
  for (let attempt = 0; attempt < 3; attempt += 1) {
    healthResult = new Promise(() => {});
    const check = fixture.window.__codeyRefreshRuntimeHealth();
    fixture.advanceClock(10_000);
    const timeout = fixture.activeTimers().filter((timer) => timer.delay === 3_250).at(-1);
    timeout.cleared = true;
    timeout.callback();
    await check;
  }
  const button = fixture.document.getElementById("codey-settings-button");
  assert.notEqual(button.getAttribute("data-codey-runtime-state"), "unavailable");
  assert.equal(fixture.window.__codeyRuntimeHealth?.consecutiveFailures ?? 0, 0);
});

test("pauses Codey health checks while the page is hidden and resumes immediately", async () => {
  let healthCalls = 0;
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") return { status: "ok", availableUpdate: null };
    if (path === "/backend/health") {
      healthCalls += 1;
      return { status: "ok" };
    }
    throw new Error(`unexpected bridge path: ${path}`);
  });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(healthCalls, 1);

  fixture.document.visibilityState = "hidden";
  fixture.dispatchDocumentEvent("visibilitychange");
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 30_000),
    false,
  );
  await fixture.window.__codeyRefreshRuntimeHealth();
  assert.equal(healthCalls, 1);

  fixture.document.visibilityState = "visible";
  fixture.dispatchDocumentEvent("visibilitychange");
  const immediateTimer = fixture.activeTimers().find((timer) => timer.delay === 0);
  assert.ok(immediateTimer);
  immediateTimer.cleared = true;
  immediateTimer.callback();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(healthCalls, 2);
  assert.equal(
    fixture.activeTimers().some((timer) => timer.delay === 30_000),
    true,
  );
});

test("settings overlay preloads on a hover dwell, press, or focus but not a drive-by pass", async () => {
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") return { status: "ok", availableUpdate: null };
    if (path === "/backend/health") return { status: "ok" };
    throw new Error(`unexpected bridge path: ${path}`);
  });
  await new Promise((resolve) => setImmediate(resolve));
  const button = fixture.document.getElementById("codey-settings-button");
  let loads = 0;
  fixture.window.__codeySettingsOverlay = {
    __codeyLazyLoader: true,
    load: async () => {
      loads += 1;
      throw new Error("passive preload failures stay silent");
    },
    toggle() {},
  };
  const preloadTimer = () => fixture.activeTimers().filter((timer) => timer.delay === 120).at(-1);

  button.dispatchEvent({ type: "pointerenter" });
  const pass = preloadTimer();
  assert.equal(pass?.cleared, false, "hovering schedules a preload");
  button.dispatchEvent({ type: "pointerleave" });
  assert.equal(pass.cleared, true, "a drive-by pass cancels the preload");
  assert.equal(loads, 0);

  button.dispatchEvent({ type: "pointerenter" });
  const dwell = preloadTimer();
  dwell.cleared = true;
  dwell.callback();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loads, 1);

  button.dispatchEvent({ type: "pointerdown" });
  button.dispatchEvent({ type: "focus" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loads, 3);
  assert.deepEqual(fixture.alerts, []);
});

test("settings overlay preload is skipped for a non-lazy overlay and while the runtime is unavailable", async () => {
  let healthy = false;
  const fixture = createStartupUpdateFixture(async (path) => {
    if (path === "/backend/status") return { status: "ok", availableUpdate: null };
    if (path === "/backend/health") {
      return healthy ? { status: "ok" } : { status: "failed", code: "bridge_unavailable" };
    }
    throw new Error(`unexpected bridge path: ${path}`);
  });
  await new Promise((resolve) => setImmediate(resolve));
  const button = fixture.document.getElementById("codey-settings-button");
  assert.equal(button.getAttribute("data-codey-runtime-state"), "unavailable");

  let loads = 0;
  const overlay = { __codeyLazyLoader: true, load: async () => { loads += 1; }, toggle() {} };
  fixture.window.__codeySettingsOverlay = overlay;
  button.dispatchEvent({ type: "pointerdown" });
  button.dispatchEvent({ type: "focus" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loads, 0, "no preload while the runtime is unavailable");

  healthy = true;
  await fixture.window.__codeyRefreshRuntimeHealth();
  assert.notEqual(button.getAttribute("data-codey-runtime-state"), "unavailable");
  button.dispatchEvent({ type: "pointerdown" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loads, 1, "a healthy runtime preloads the lazy loader");

  fixture.window.__codeySettingsOverlay = { load: overlay.load, toggle() {} };
  button.dispatchEvent({ type: "pointerdown" });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(loads, 1, "no preload when the overlay is not the lazy loader");
});

const createSidebarFooterFixture = ({
  profileLabel = "打开个人资料菜单",
  profileReactId = null,
  quotaLabel = "用量",
  quotaDescription = "5 小时用量：剩余 48%。每周用量：剩余 37%",
  quotaReactId = null,
  withQuota = true,
  withQuotaSvg = true,
  withSuspenseFallback = false,
  withUpdatePill = false,
} = {}) => {
  const navRoot = new FakeElement("div", { right: 320, width: 320, height: 800 });
  navRoot.setAttribute("data-sidebar-navigation-root", "");
  const contents = new FakeElement("div", { right: 320, width: 320, height: 800 });
  contents.classList.add("contents");
  const sidebarNav = new FakeElement("nav", { right: 320, width: 320, height: 720 });
  const sidebarScroll = new FakeElement("div", { right: 320, width: 320, height: 620 });
  sidebarScroll.setAttribute("data-app-action-sidebar-scroll", "");
  sidebarNav.appendChild(sidebarScroll);

  const footerSlot = new FakeElement("div", { right: 320, width: 320, height: 56, top: 744 });
  footerSlot.classList.add("relative", "z-20", "shrink-0");
  const footerCard = new FakeElement("div", { right: 320, width: 320, height: 46, top: 754 });
  footerCard.classList.add("relative", "shrink-0", "w-full");
  const divider = new FakeElement("div", { right: 320, width: 320, height: 1, top: 754 });
  divider.setAttribute("aria-hidden", "true");
  const row = new FakeElement("div", { right: 320, width: 320, height: 46, top: 754 });
  row.classList.add("flex", "items-center", "h-toolbar", "gap-2", "px-row-x");

  const leading = new FakeElement("div", { right: 260, width: 240, height: 36, top: 759 });
  leading.classList.add("min-w-0", "flex-1");
  const sidebarItem = new FakeElement("div", { right: 260, width: 240, height: 36, top: 759 });
  sidebarItem.classList.add("flex", "min-w-0", "flex-1", "items-center", "gap-0", "sidebar-item");
  const profileButton = new FakeElement("button", { right: 240, width: 220, height: 36, top: 759 });
  if (profileLabel) profileButton.setAttribute("aria-label", profileLabel);
  if (profileReactId) {
    profileButton.__reactFiber$test = {
      memoizedProps: {},
      return: { memoizedProps: { messageId: profileReactId } },
    };
  }
  sidebarItem.appendChild(profileButton);
  leading.appendChild(sidebarItem);

  const trailing = new FakeElement("div", { right: 312, width: 36, height: 36, top: 759 });
  trailing.classList.add("flex", "items-center", "empty:hidden", "gap-1", "pe-row-x");

  let quotaButton = null;
  if (withSuspenseFallback) {
    quotaButton = new FakeElement("button", { right: 312, width: 36, height: 36, top: 759 });
    quotaButton.setAttribute("aria-hidden", "true");
    quotaButton.setAttribute("data-uniform", "");
    quotaButton.disabled = true;
    trailing.appendChild(quotaButton);
  } else if (withQuota) {
    quotaButton = new FakeElement("button", { right: 312, width: 36, height: 36, top: 759 });
    quotaButton.setAttribute("data-uniform", "");
    if (quotaLabel) quotaButton.setAttribute("aria-label", quotaLabel);
    if (quotaDescription) quotaButton.setAttribute("aria-description", quotaDescription);
    if (quotaReactId) {
      quotaButton.__reactFiber$test = {
        memoizedProps: {},
        return: { memoizedProps: { messageId: quotaReactId } },
      };
    }
    if (withQuotaSvg) {
      const svg = new FakeElement("svg", { right: 306, width: 24, height: 24, top: 765 });
      svg.setAttribute("viewBox", "2.5 2.5 27 27");
      quotaButton.appendChild(svg);
    }
    trailing.appendChild(quotaButton);
  }

  let updatePill = null;
  if (withUpdatePill) {
    updatePill = new FakeElement("button", { right: 312, width: 20, height: 20, top: 767 });
    updatePill.classList.add("rounded-full", "bg-accent-solid", "h-5");
    updatePill.setAttribute("aria-label", "更新可用");
    trailing.appendChild(updatePill);
  }

  row.append(leading, trailing);
  footerCard.append(divider, row);
  footerSlot.appendChild(footerCard);
  contents.append(sidebarNav, footerSlot);
  navRoot.appendChild(contents);

  const documentElement = new FakeElement("html", { right: 1200, width: 1200, height: 800 });
  const body = documentElement.appendChild(new FakeElement("body"));
  documentElement.appendChild(navRoot);
  const timers = new Map();
  let timerSequence = 0;
  const document = {
    body,
    documentElement,
    visibilityState: "visible",
    createElement: (tag) => new FakeElement(tag),
    getElementById: (id) => documentElement.querySelector(`#${id}`),
    querySelector: (selector) => documentElement.querySelector(selector),
    querySelectorAll: (selector) => documentElement.querySelectorAll(selector),
  };
  const window = {
    addEventListener() {},
    clearTimeout: (id) => timers.delete(id),
    dispatchEvent() {},
    getComputedStyle: (element) => ({
      display: element.visible ? "flex" : "none",
      visibility: element.visible ? "visible" : "hidden",
      position: element === footerSlot ? "relative" : "static",
      bottom: "auto",
      flexShrink: element === footerSlot ? "0" : "1",
    }),
    localStorage: { getItem: () => null, key: () => null, length: 0, setItem() {} },
    setTimeout: (handler) => {
      timerSequence += 1;
      timers.set(timerSequence, handler);
      return timerSequence;
    },
  };
  window.window = window;
  return {
    document,
    documentElement,
    footerCard,
    footerSlot,
    navRoot,
    profileButton,
    quotaButton,
    row,
    timers,
    trailing,
    updatePill,
    window,
  };
};

test("mounts left of the right-side quota icon in the 26.1204 single-sidebar footer and coexists with account usage", async () => {
  const fixture = createSidebarFooterFixture({ withUpdatePill: true });
  const resetsAt = Math.floor(Date.now() / 1000) + 4 * 3600;
  fixture.window.__codeyReadAccountRateLimits = async () => ({ status: "unavailable" });
  fixture.window.__codexSessionDeleteBridge = async (path) => (
    path === "/account/usage"
      ? {
          status: "ok",
          planType: "plus",
          fetchedAt: Math.floor(Date.now() / 1000),
          primary: { usedPercent: 52, windowMinutes: 300, resetsAt },
          secondary: { usedPercent: 63, windowMinutes: 10080, resetsAt },
        }
      : { status: "ok" }
  );

  runRendererInShell(fixture);

  const button = fixture.document.getElementById("codey-settings-button");
  assert.ok(button, "Codey button should mount in single-sidebar footer");
  assert.equal(button.parentElement, fixture.trailing);
  assert.equal(button.nextElementSibling, fixture.quotaButton);
  assert.deepEqual(fixture.trailing.children, [button, fixture.quotaButton, fixture.updatePill]);
  assert.equal(button.dataset.codeySidebarSlot, "true");
  assert.equal(button.dataset.codeyRailSlot, undefined);
  assert.equal(button.hasAttribute("data-codey-rail-slot"), false);

  const injectedStyle = fixture.document.getElementById("codey-core-injected-style");
  assert.match(
    injectedStyle.textContent,
    /#codey-settings-button\[data-codey-sidebar-slot="true"\] \{[^}]*width: var\(--control-size-lg, 36px\);/,
  );

  // Stable repeat scans must skip geometry reads.
  fixture.navRoot.rectReads = 0;
  fixture.trailing.rectReads = 0;
  fixture.quotaButton.rectReads = 0;
  fixture.window.__codeyRendererScan();
  assert.equal(fixture.navRoot.rectReads, 0);
  assert.equal(fixture.trailing.rectReads, 0);
  assert.equal(fixture.quotaButton.rectReads, 0);

  // Account usage mounts in the same footer slot above the profile/quota row without disturbing the button.
  await fixture.window.__codeyRefreshAccountUsage();
  const usage = fixture.document.getElementById("codey-account-usage");
  assert.ok(usage);
  assert.equal(usage.parentElement, fixture.footerSlot);
  assert.deepEqual(fixture.footerSlot.children, [usage, fixture.footerCard]);
  assert.deepEqual(fixture.trailing.children, [button, fixture.quotaButton, fixture.updatePill]);

  // Modal aria-hidden keeps the sidebar slot. Hiding or detaching the sidebar moves the same button.
  fixture.navRoot.setAttribute("aria-hidden", "true");
  fixture.window.__codeyRendererScan();
  assert.equal(fixture.document.getElementById("codey-settings-button"), button);
  fixture.navRoot.removeAttribute("aria-hidden");

  fixture.navRoot.setAttribute("hidden", "");
  fixture.window.__codeyRendererScan();
  assert.equal(button.parentElement, fixture.document.body);
  fixture.navRoot.removeAttribute("hidden");
  fixture.window.__codeyRendererScan();
  assert.equal(button.parentElement, fixture.trailing);

  fixture.navRoot.remove();
  fixture.window.__codeyRendererScan();
  assert.equal(button.parentElement, fixture.document.body);
  fixture.documentElement.appendChild(fixture.navRoot);
  fixture.window.__codeyRendererScan();
  assert.equal(button.nextElementSibling, fixture.quotaButton);
  assert.deepEqual(fixture.document.querySelectorAll("#codey-settings-button"), [button]);
});

test("does not mount into a legacy icon rail that has no single-sidebar footer", () => {
  const fixture = createSidebarFooterFixture();
  fixture.navRoot.remove();
  const rail = new FakeElement("nav", { right: 52, width: 52, height: 846, top: 44 });
  rail.setAttribute("data-app-navigation-rail", "true");
  const cluster = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const helpSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 806 });
  const help = new FakeElement("button", { right: 44, width: 36, height: 36, top: 806 });
  help.setAttribute("aria-label", "帮助菜单");
  const profileSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 850 });
  const profile = new FakeElement("button", { right: 44, width: 36, height: 36, top: 850 });
  profile.setAttribute("aria-label", "打开个人资料菜单");
  helpSlot.appendChild(help);
  profileSlot.appendChild(profile);
  cluster.append(helpSlot, profileSlot);
  rail.appendChild(cluster);
  fixture.documentElement.appendChild(rail);

  runRendererInShell(fixture);
  fixture.window.__codeyRendererScan();

  const button = fixture.document.getElementById("codey-settings-button");
  assert.equal(button.parentElement, fixture.document.body);
  assert.equal(button.dataset.codeySidebarSlot, "false");
  assert.equal(rail.querySelector("#codey-settings-button"), null);
  assert.equal(fixture.documentElement.querySelector("[data-codey-rail-slot]"), null);
});

test("detects sidebar footer quota icons locale-independently via React ID, SVG viewBox, Suspense fallback, and empty trailing transitions", () => {
  // 1. React internal ID with non-EN/zh labels
  {
    const fixture = createSidebarFooterFixture({
      profileLabel: "プロフィールメニューを開く",
      profileReactId: "codex.profileFooter.openProfileMenu",
      quotaLabel: "使用状況",
      quotaDescription: "",
      quotaReactId: "codex.ambientUsage.railMenu.usage",
      withQuotaSvg: false,
      withUpdatePill: true,
    });
    runRendererInShell(fixture);
    const button = fixture.document.getElementById("codey-settings-button");
    assert.ok(button);
    assert.deepEqual(fixture.trailing.children, [button, fixture.quotaButton, fixture.updatePill]);
  }

  // 2. Double-arc gauge SVG viewBox with arbitrary locale label and no React fiber
  {
    const fixture = createSidebarFooterFixture({
      profileLabel: "Profilmenü öffnen",
      quotaLabel: "Kontingent",
      quotaDescription: "",
      withQuotaSvg: true,
    });
    runRendererInShell(fixture);
    const button = fixture.document.getElementById("codey-settings-button");
    assert.ok(button);
    assert.equal(button.parentElement, fixture.trailing);
    assert.equal(button.nextElementSibling, fixture.quotaButton);
  }

  // 3. Suspense fallback -> resolved AmbientUsageRailMenu button transition
  {
    const fixture = createSidebarFooterFixture({
      withQuota: false,
      withSuspenseFallback: true,
    });
    runRendererInShell(fixture);
    const button = fixture.document.getElementById("codey-settings-button");
    assert.ok(button);
    assert.deepEqual(fixture.trailing.children, [button, fixture.quotaButton]);

    const resolvedQuota = new FakeElement("button", { right: 312, width: 36, height: 36, top: 759 });
    resolvedQuota.setAttribute("aria-label", "Usage");
    resolvedQuota.setAttribute("data-uniform", "");
    fixture.quotaButton.remove();
    fixture.trailing.appendChild(resolvedQuota);
    fixture.window.__codeyRendererScan();
    assert.deepEqual(fixture.trailing.children, [button, resolvedQuota]);

    resolvedQuota.rectReads = 0;
    fixture.window.__codeyRendererScan();
    assert.equal(resolvedQuota.rectReads, 0, "re-anchored sidebar button fast-paths subsequent scans");
  }

  // 4. Initially empty trailing slot -> native quota button prepended or appended later
  {
    const fixture = createSidebarFooterFixture({
      withQuota: false,
      withSuspenseFallback: false,
    });
    runRendererInShell(fixture);
    const button = fixture.document.getElementById("codey-settings-button");
    assert.ok(button, "Codey button still mounts in trailing slot when quota icon is absent");
    assert.deepEqual(fixture.trailing.children, [button]);

    const lateQuota = new FakeElement("button", { right: 312, width: 36, height: 36, top: 759 });
    lateQuota.setAttribute("aria-label", "用量");
    lateQuota.setAttribute("data-uniform", "");
    fixture.trailing.insertBefore(lateQuota, button);
    assert.deepEqual(fixture.trailing.children, [lateQuota, button]);

    fixture.window.__codeyRendererScan();
    assert.deepEqual(
      fixture.trailing.children,
      [button, lateQuota],
      "prepended native quota button must re-anchor Codey button back to its left",
    );
  }
});

test("moves the same button out of an offscreen sidebar and back when it reappears", () => {
  const fixture = createSidebarFooterFixture();
  let observed;
  let notify;
  fixture.IntersectionObserver = class {
    constructor(callback) { notify = callback; }
    observe(target) { observed = target; }
    disconnect() { observed = null; }
  };
  runRendererInShell(fixture);
  const button = fixture.document.getElementById("codey-settings-button");
  const changeVisibility = (target, isIntersecting) => {
    assert.equal(observed, target);
    notify([{ target, isIntersecting }]);
    assert.equal(fixture.timers.size, 1);
    const [scan] = fixture.timers.values();
    fixture.timers.clear();
    scan();
  };
  button.right = 0;
  changeVisibility(button, false);
  assert.equal(button.parentElement, fixture.document.body);
  button.right = 100;
  changeVisibility(fixture.navRoot, true);
  assert.equal(button.nextElementSibling, fixture.quotaButton);
  assert.equal(observed, button);
});

test("floats a working settings button until the sidebar footer is available", () => {
  const fixture = createSidebarFooterFixture({ withQuota: false });
  fixture.profileButton.visible = false;
  fixture.window.__codexSessionDeleteBridge = async () => ({ status: "ok" });
  runRendererInShell(fixture);

  const button = fixture.document.getElementById("codey-settings-button");
  assert.equal(button.parentElement, fixture.document.body);
  assert.equal(button.dataset.codeySidebarSlot, "false");
  let toggles = 0;
  fixture.window.__codeySettingsOverlay = { toggle() { toggles++; } };
  button.dispatchEvent({ type: "click", preventDefault() {}, stopPropagation() {} });
  assert.equal(toggles, 1);
  fixture.profileButton.visible = true;
  fixture.window.__codeyRendererScan();
  assert.equal(button.parentElement, fixture.trailing);
  assert.equal(button.dataset.codeySidebarSlot, "true");
});
