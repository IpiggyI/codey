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

test("mounts above the native help entry in the navigation rail footer", () => {
  const header = new FakeElement("header", { right: 1200 });
  header.appendChild(new FakeElement("button", { right: 1192, width: 28 }));
  const rail = new FakeElement("nav", { right: 52, width: 52, height: 846, top: 44 });
  rail.setAttribute("data-app-navigation-rail", "true");
  const scroller = new FakeElement("div", { right: 46, width: 40, height: 750, top: 50 });
  const cluster = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const stack = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const helpSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 806 });
  const help = new FakeElement("button", { right: 44, width: 36, height: 36, top: 806 });
  help.setAttribute("aria-label", "帮助菜单");
  const profileSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 850 });
  const profile = new FakeElement("button", { right: 44, width: 36, height: 36, top: 850 });
  profile.setAttribute("aria-label", "打开个人资料菜单");
  helpSlot.appendChild(help);
  profileSlot.appendChild(profile);
  stack.append(helpSlot, profileSlot);
  cluster.appendChild(stack);
  rail.append(scroller, cluster);
  const documentElement = new FakeElement("html");
  documentElement.append(header, rail);
  const elementsById = new Map();
  const document = {
    body: new FakeElement("body"),
    documentElement,
    visibilityState: "visible",
    addEventListener() {},
    createElement: (tagName) => {
      const element = new FakeElement(tagName);
      let id = "";
      Object.defineProperty(element, "id", {
        configurable: true,
        get: () => id,
        set: (value) => {
          if (id) elementsById.delete(id);
          id = String(value || "");
          if (id) elementsById.set(id, element);
        },
      });
      return element;
    },
    getElementById: (id) => {
      const element = elementsById.get(id);
      return element?.isConnected ? element : null;
    },
    querySelector: (selector) =>
      rail.isConnected === true && String(selector).includes("data-app-navigation-rail")
        ? rail
        : null,
    querySelectorAll: (selector) => selector === "header" ? [header] : [],
    removeEventListener() {},
  };
  const window = {
    addEventListener() {},
    clearTimeout() {},
    dispatchEvent() {},
    getComputedStyle: (element) => ({
      display: element.visible ? "flex" : "none",
      visibility: element.visible ? "visible" : "hidden",
    }),
    innerWidth: 1200,
    localStorage: { getItem: () => null, key: () => null, length: 0, setItem() {} },
    setTimeout: () => 1,
  };
  window.window = window;
  runRenderer({
    console,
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

  const button = document.getElementById("codey-settings-button");
  assert.equal(button.parentElement, stack);
  assert.equal(button.dataset.codeyRailSlot, "true");
  assert.equal(button.hasAttribute("data-codey-native-slot"), false);
  assert.match(button.innerHTML, /<img class="codey-settings-icon" src="__CODEY_APP_ICON_DATA_URL__"/);
  assert.doesNotMatch(button.innerHTML, /<svg/);
  assert.equal(stack.children[0], button, "the Codey entry sits above the help entry");
  assert.equal(button.nextElementSibling, helpSlot);
  assert.equal(document.getElementById("codey-settings-button-measure"), null);
  assert.equal(header.querySelector("#codey-settings-button"), null, "the header keeps only native actions");

  const reads = rail.rectReads;
  window.__codeyRendererScan();
  assert.equal(rail.rectReads, reads, "stable rail mounts skip geometry reads");

  const replacement = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const replacementHelp = new FakeElement("button", { right: 44, width: 36, height: 36, top: 806 });
  replacementHelp.setAttribute("aria-label", "帮助菜单");
  replacement.appendChild(replacementHelp);
  stack.remove();
  cluster.appendChild(replacement);
  window.__codeyRendererInvalidateHeaderMount();
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button").parentElement, replacement);
  assert.equal(replacement.children[0], document.getElementById("codey-settings-button"));

  rail.remove();
  window.__codeyRendererInvalidateHeaderMount();
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button"), null);
  documentElement.appendChild(rail);
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button").parentElement, replacement);
});

const createStartupUpdateFixture = (bridge) => {
  const rail = new FakeElement("nav", { right: 52, width: 52, height: 846, top: 44 });
  rail.setAttribute("data-app-navigation-rail", "true");
  const railCluster = new FakeElement("div", { right: 44, width: 36, height: 36, top: 850 });
  const railStack = new FakeElement("div", { right: 44, width: 36, height: 36, top: 850 });
  const railProfileSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 850 });
  const railProfile = new FakeElement("button", { right: 44, width: 36, height: 36, top: 850 });
  railProfile.setAttribute("aria-label", "打开个人资料菜单");
  railProfileSlot.appendChild(railProfile);
  railStack.appendChild(railProfileSlot);
  railCluster.appendChild(railStack);
  rail.appendChild(railCluster);
  const documentElement = new FakeElement("html");
  documentElement.appendChild(rail);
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
    querySelector: (selector) =>
      rail.isConnected === true && String(selector).includes("data-app-navigation-rail")
        ? rail
        : null,
    querySelectorAll: () => [],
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
    getComputedStyle: () => ({ display: "flex", visibility: "visible" }),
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

test("repeated scans fast-path an already mounted rail button without layout reads", () => {
  const rail = new FakeElement("nav", { right: 52, width: 52, height: 846, top: 44 });
  rail.setAttribute("data-app-navigation-rail", "true");
  const cluster = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const stack = new FakeElement("div", { right: 44, width: 36, height: 80, top: 806 });
  const profileSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 850 });
  const profile = new FakeElement("button", { right: 44, width: 36, height: 36, top: 850 });
  profile.setAttribute("aria-label", "打开个人资料菜单");
  profileSlot.appendChild(profile);
  stack.appendChild(profileSlot);
  cluster.appendChild(stack);
  rail.appendChild(cluster);
  const documentElement = new FakeElement("html");
  documentElement.appendChild(rail);

  let railQueries = 0;
  const document = {
    body: new FakeElement("body"),
    documentElement,
    createElement: (tagName) => new FakeElement(tagName),
    getElementById: (id) => documentElement.querySelector(`#${id}`),
    querySelector: (selector) => {
      if (String(selector).includes("data-app-navigation-rail")) {
        railQueries += 1;
        return rail.isConnected ? rail : null;
      }
      return null;
    },
    querySelectorAll: () => [],
  };
  const window = {
    addEventListener() {},
    alert() {},
    clearTimeout() {},
    getComputedStyle: () => ({ display: "flex", visibility: "visible" }),
    setTimeout: () => 1,
  };
  window.window = window;

  runRenderer({
    console,
    document,
    HTMLElement: FakeElement,
    location: { pathname: "/", search: "" },
    MutationObserver: class {
      observe() {}
      disconnect() {}
    },
    URLSearchParams,
    window,
  });

  const codeyButton = document.getElementById("codey-settings-button");
  assert.ok(codeyButton);
  assert.equal(codeyButton.parentElement, stack);
  railQueries = 0;
  for (const element of [rail, cluster, stack, profileSlot, profile, codeyButton]) {
    element.rectReads = 0;
  }
  for (let scan = 0; scan < 10; scan += 1) {
    window.__codeyRendererScan();
  }
  assert.equal(railQueries, 0);
  assert.equal(rail.rectReads, 0);
  assert.equal(stack.rectReads, 0);
  assert.equal(profile.rectReads, 0);
  assert.equal(codeyButton.rectReads, 0);
  assert.deepEqual(stack.children, [codeyButton, profileSlot]);

  const helpSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 806 });
  const help = new FakeElement("button", { right: 44, width: 36, height: 36, top: 806 });
  help.setAttribute("aria-label", "帮助菜单");
  helpSlot.appendChild(help);
  stack.insertBefore(helpSlot, profileSlot);
  window.__codeyRendererInvalidateHeaderMount();
  window.__codeyRendererScan();

  assert.ok(railQueries > 0);
  assert.equal(codeyButton.__codeyRailAnchor, helpSlot);
  assert.equal(codeyButton.dataset.codeyRailSlot, "true");
  assert.deepEqual(stack.children, [codeyButton, helpSlot, profileSlot]);
});

const createProfileRailFixture = ({ label = "打开个人资料菜单", profileVisible = true } = {}) => {
  const header = new FakeElement("header", { right: 1200 });
  header.appendChild(new FakeElement("button", { right: 1192, width: 28 }));
  const rail = new FakeElement("nav", { right: 52, width: 52, height: 846, top: 44 });
  rail.setAttribute("data-app-navigation-rail", "true");
  const cluster = new FakeElement("div", { right: 44, width: 36, height: 36, top: 850 });
  const stack = new FakeElement("div", { right: 44, width: 36, height: 36, top: 850 });
  const profileSlot = new FakeElement("span");
  const profile = new FakeElement("button", { visible: profileVisible });
  profile.setAttribute("aria-label", label);
  profileSlot.appendChild(profile);
  stack.appendChild(profileSlot);
  cluster.appendChild(stack);
  rail.appendChild(cluster);
  const documentElement = new FakeElement("html");
  documentElement.appendChild(header);
  documentElement.appendChild(rail);
  const elementsById = new Map();
  const document = {
    body: new FakeElement("body"),
    documentElement,
    visibilityState: "visible",
    addEventListener() {},
    createElement: (tagName) => {
      const element = new FakeElement(tagName);
      let id = "";
      Object.defineProperty(element, "id", {
        configurable: true,
        get: () => id,
        set: (value) => {
          if (id) elementsById.delete(id);
          id = String(value || "");
          if (id) elementsById.set(id, element);
        },
      });
      return element;
    },
    getElementById: (id) => {
      const element = elementsById.get(id);
      return element?.isConnected ? element : null;
    },
    querySelector: (selector) =>
      rail.isConnected === true && String(selector).includes("data-app-navigation-rail")
        ? rail
        : null,
    querySelectorAll: (selector) => selector === "header" ? [header] : [],
    removeEventListener() {},
  };
  const window = {
    addEventListener() {},
    clearTimeout() {},
    dispatchEvent() {},
    getComputedStyle: (element) => ({
      display: element.visible ? "flex" : "none",
      visibility: element.visible ? "visible" : "hidden",
    }),
    innerWidth: 1200,
    localStorage: { getItem: () => null, key: () => null, length: 0, setItem() {} },
    setTimeout: () => 1,
  };
  window.window = window;
  runRenderer({
    console,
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

  return { document, window, documentElement, header, rail, stack, profile, profileSlot };
};

test("mounts above the profile menu when the navigation rail has no help entry", () => {
  for (const label of ["打开个人资料菜单", "Open profile menu"]) {
    const { document, header, stack, profileSlot, window } = createProfileRailFixture({ label });
    const button = document.getElementById("codey-settings-button");
    assert.ok(button);
    assert.equal(button.parentElement, stack);
    assert.equal(button.nextElementSibling, profileSlot);
    assert.equal(button.dataset.codeyRailSlot, "true");
    assert.equal(header.querySelector("#codey-settings-button"), null);
    window.__codeyRendererScan();
    assert.equal(document.getElementById("codey-settings-button"), button);
  }
});

test("waits for a visible footer entry instead of falling back to the header", () => {
  const { document, header, profile, stack, window } = createProfileRailFixture({ profileVisible: false });
  assert.equal(document.getElementById("codey-settings-button"), null);
  assert.equal(header.querySelector("#codey-settings-button"), null);
  profile.visible = true;
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button").parentElement, stack);
});

test("keeps the rail entry while Codex marks the rail aria-hidden for a modal", () => {
  const { document, header, rail, stack, window } = createProfileRailFixture();
  const button = document.getElementById("codey-settings-button");
  assert.equal(button.parentElement, stack);
  // Codex 的模态对话框只给背景内容补 aria-hidden，图标栏布局不变，入口应保持挂载。
  rail.setAttribute("aria-hidden", "true");
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button"), button);
  assert.equal(button.parentElement, stack);
  assert.equal(header.querySelector("#codey-settings-button"), null);
  // 模态期间 React 重建底部堆栈时，入口也能直接挂回新容器。
  const replacement = new FakeElement("div", { right: 44, width: 36, height: 36, top: 850 });
  const replacementSlot = new FakeElement("span", { right: 44, width: 36, height: 36, top: 850 });
  const replacementProfile = new FakeElement("button", { right: 44, width: 36, height: 36, top: 850 });
  replacementProfile.setAttribute("aria-label", "打开个人资料菜单");
  replacementSlot.appendChild(replacementProfile);
  replacement.appendChild(replacementSlot);
  stack.remove();
  rail.children.at(-1).appendChild(replacement);
  window.__codeyRendererScan();
  const remounted = document.getElementById("codey-settings-button");
  assert.ok(remounted);
  assert.equal(remounted.parentElement, replacement);
  assert.equal(remounted.nextElementSibling, replacementSlot);
  rail.removeAttribute("aria-hidden");
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button"), remounted);
  // 真实隐藏（hidden）的图标栏仍然不算可用挂载。
  rail.setAttribute("hidden", "");
  window.__codeyRendererScan();
  assert.equal(document.getElementById("codey-settings-button"), null);
  rail.removeAttribute("hidden");
  window.__codeyRendererScan();
  const restored = document.getElementById("codey-settings-button");
  assert.ok(restored);
  assert.equal(restored.parentElement, replacement);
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
