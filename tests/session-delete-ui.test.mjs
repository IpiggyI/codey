import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

import { FakeElementCore } from "./helpers/fake-element.mjs";

const source = readFileSync(new URL("../public/codey-inject.js", import.meta.url), "utf8");
const nativeDiscardSource = readFileSync(new URL("./fixtures/codex-session-discard.js", import.meta.url), "utf8");

function nativeDeletionManager(events, release = async () => {}) {
  const { discardConversationFromCache } = vm.runInNewContext(`${nativeDiscardSource}; codexSessionDiscard`, { gz: 5000 });
  return {
    discardConversationFromCache,
    hostId: "local",
    getHostId() { return "local"; },
    getConversation() { return null; },
    threadStore: { isEphemeralConversation: () => false },
    runtime: { threadMode: () => "durable" },
    async sendRequest(method, params) {
      events.push(`${method}:${params.threadId}`);
      await release();
    },
    conversationCacheEvictor: { evictConversation(id) { events.push(`evict:${id}`); } },
    handleThreadDeletion(ids) { events.push(`notify:${ids.join(",")}`); },
    refreshRecentConversations() { events.push("refresh"); },
  };
}

class FakeElement extends FakeElementCore {
  constructor(tagName = "div", attributes = {}) {
    super(tagName, { attributes });
    this.innerHTML = "";
    this.isContentEditable = attributes.contenteditable === "true";
  }

  setAttribute(name, value) {
    super.setAttribute(name, value);
    if (name === "contenteditable") {
      this.isContentEditable = String(value) === "true";
    }
  }

  append(...children) {
    children.forEach((child) => this.appendChild(child));
  }

  click() {
    const event = {
      composedPath: () => [this],
      preventDefault() {},
      stopImmediatePropagation() {},
      stopPropagation() {},
    };
    for (const listener of this.listeners.get("click") || []) listener(event);
  }

  dispatch(type) {
    for (const listener of this.listeners.get(type) || []) listener({ type });
  }

  focus() {}

  getBoundingClientRect() {
    if (this.hasAttribute("data-codey-session-delete")) {
      return { bottom: 124, height: 24, left: 230, right: 254, top: 100, width: 24 };
    }
    if (this.hasAttribute("data-app-action-sidebar-project-row")) {
      return { bottom: 32, height: 32, left: 0, right: 248, top: 0, width: 248 };
    }
    if (this.getAttribute("aria-label") === "项目操作") {
      return { bottom: 28, height: 24, left: 220, right: 244, top: 4, width: 24 };
    }
    return { bottom: 0, height: 110, left: 0, right: 248, top: 0, width: 248 };
  }

  getClientRects() {
    return [this.getBoundingClientRect()];
  }

  insertAdjacentElement(position, element) {
    assert.ok(position === "beforebegin" || position === "afterend");
    const siblings = this.parentElement.children;
    const index = siblings.indexOf(this);
    element.remove();
    element.parentElement = this.parentElement;
    siblings.splice(position === "beforebegin" ? index : index + 1, 0, element);
    return element;
  }

}

function loadInjection({
  bridge,
  sessionController,
  localManager,
  codexAssets,
  dispatcher = async () => {},
  now = () => Date.now(),
  tasksSectionHeading = "Tasks",
  tasksSectionLabel = "",
  tasksOptionsLabel = "任务侧边栏选项",
  newTaskLabel = "新建任务",
  work = false,
  archiveAction = () => {},
  directArchiveButton = false,
  withPinButton = false,
} = {}) {
  const body = new FakeElement("body");
  const documentElement = new FakeElement("html");
  const thread = new FakeElement("div", {
    "data-app-action-sidebar-thread-active": "false",
    "data-app-action-sidebar-thread-id": "local:thread-1",
    "data-app-action-sidebar-thread-title": "待删除会话",
  });
  const actionBar = new FakeElement("div", { class: "flex" });
  const hoverCard = new FakeElement("div", { class: "contents" });
  const archiveTooltip = new FakeElement("span");
  const archiveButton = new FakeElement("button", {
    "aria-label": "归档任务",
    class: "native-thread-action",
  });
  const menuWrapper = new FakeElement("div", { role: "presentation" });
  const menuButton = new FakeElement("button", {
    "aria-label": "聊天操作", "aria-haspopup": "menu", class: "native-thread-action",
  });
  const pinWrapper = new FakeElement("span", { class: "contents" });
  const pinButton = new FakeElement("button", { "aria-label": "置顶聊天" });
  const actionsFiber = { memoizedProps: {
    archive: archiveAction, getMenuItems: () => [], retainArchiveAction: false,
  } };
  const rootFiber = { stateNode: {} };
  rootFiber.stateNode.current = rootFiber;
  let ancestors = rootFiber;
  // The installed Codex sidebar has 312 ancestors from the menu to the root.
  for (let depth = 0; depth < 309; depth += 1) ancestors = { return: ancestors };
  actionsFiber.return = ancestors;
  menuButton.__reactFiber$test = { return: actionsFiber };
  const project = new FakeElement("div", {
    "data-app-action-sidebar-project-id": "/Users/test/workspace",
    "data-app-action-sidebar-project-row": "",
  });
  const projectActionButton = new FakeElement("button", {
    "aria-label": "项目操作",
    class: "native-project-action",
  });
  const tasksSection = new FakeElement("section", {
    "data-app-action-sidebar-section": "",
    "data-app-action-sidebar-section-heading": tasksSectionHeading,
  });
  const tasksTitleRow = new FakeElement("div");
  const tasksTitleLabel = new FakeElement("div");
  const tasksTitleLabelInner = new FakeElement("div");
  const tasksToggle = new FakeElement("button", {
    "data-app-action-sidebar-section-toggle": "",
  });
  tasksToggle.textContent = tasksSectionLabel;
  const tasksActionBar = new FakeElement("div");
  const tasksOptionsButton = new FakeElement("button", {
    "aria-label": tasksOptionsLabel,
    class: "native-tasks-header-action",
  });
  const newTaskButton = new FakeElement("button", {
    "aria-label": newTaskLabel,
    class: "native-tasks-header-action",
  });
  body.appendChild(thread);
  body.appendChild(project);
  body.appendChild(tasksSection);
  if (directArchiveButton) {
    thread.appendChild(hoverCard);
    hoverCard.appendChild(actionBar);
    if (withPinButton) actionBar.appendChild(pinButton);
    actionBar.appendChild(archiveButton);
  } else {
    thread.appendChild(actionBar);
    if (work) {
      actionBar.append(menuWrapper, pinWrapper);
      menuWrapper.appendChild(menuButton);
      pinWrapper.appendChild(pinButton);
    } else actionBar.appendChild(archiveTooltip);
    archiveTooltip.appendChild(archiveButton);
  }
  project.appendChild(projectActionButton);
  tasksSection.appendChild(tasksTitleRow);
  tasksTitleRow.append(tasksTitleLabel, tasksActionBar);
  tasksTitleLabel.appendChild(tasksTitleLabelInner);
  tasksTitleLabelInner.appendChild(tasksToggle);
  tasksActionBar.append(tasksOptionsButton, newTaskButton);

  const placeholder = new FakeElement();
  const bridgeCalls = [];
  const dispatcherCalls = [];
  const reloadCalls = [];
  const timers = new Map();
  let nextTimerId = 0;
  const location = { pathname: "/", reload() { reloadCalls.push(true); }, search: "" };
  const documentListeners = new Map();
  const windowListeners = new Map();
  const addTrackedListener = (map, type, listener) => {
    map.set(type, [...(map.get(type) || []), listener]);
  };
  const removeTrackedListener = (map, type, listener) => {
    if (!listener) {
      map.delete(type);
      return;
    }
    map.set(type, (map.get(type) || []).filter((entry) => entry !== listener));
  };
  const document = {
    activeElement: null,
    body,
    documentElement,
    scripts: codexAssets ? Object.keys(codexAssets).map((src) => ({ src }))
      : localManager ? [{ src: "app://-/assets/app-shared-session-delete.js" }] : [],
    addEventListener(type, listener) {
      addTrackedListener(documentListeners, type, listener);
    },
    createElement(tagName) {
      return new FakeElement(tagName);
    },
    getElementById(id) {
      if (["codey-injected-style", "codey-settings-button", "codey-message-toolbar"].includes(id)) {
        return placeholder;
      }
      return [...body.querySelectorAll("[id]"), ...documentElement.querySelectorAll("[id]")]
        .find((element) => element.id === id || element.getAttribute("id") === id) || null;
    },
    querySelector(selector) {
      return this.querySelectorAll(selector)[0] || null;
    },
    querySelectorAll(selector) {
      if (selector === "[data-app-action-sidebar-thread-id][data-app-action-sidebar-thread-title]") {
        return body
          .querySelectorAll("[data-app-action-sidebar-thread-id]")
          .filter((element) => element.hasAttribute("data-app-action-sidebar-thread-title"));
      }
      if (selector === '[data-app-action-sidebar-thread-active="true"]') {
        return body.querySelectorAll("[data-app-action-sidebar-thread-id]")
          .filter((element) => element.getAttribute("data-app-action-sidebar-thread-active") === "true");
      }
      if (selector === "[data-app-action-sidebar-project-row][data-app-action-sidebar-project-id]") {
        return project.parentElement ? [project] : [];
      }
      if (selector === "[data-app-action-sidebar-section]") {
        return tasksSection.parentElement ? [tasksSection] : [];
      }
      if (selector === "button[aria-label]") {
        return body.querySelectorAll("button").filter((button) => button.hasAttribute("aria-label"));
      }
      if (selector === "button, [role=button], a") {
        return body.querySelectorAll("button, [role=button], a");
      }
      if (selector === "[data-codey-message-select], [data-codey-session-delete]") {
        return body.querySelectorAll(selector);
      }
      if (selector === "button[aria-label], [role=button]") {
        return body.querySelectorAll("button, [role=button]")
          .filter((el) => el.hasAttribute("aria-label") || el.getAttribute("role") === "button");
      }
      if (selector === "[data-browser-sidebar-webview]" || selector === "webview") {
        return body.querySelectorAll(selector);
      }
      return [];
    },
    removeEventListener(type, listener) {
      removeTrackedListener(documentListeners, type, listener);
    },
  };
  const window = {
    __codexSessionDeleteBridge: async (path, payload) => {
      bridgeCalls.push({ path, payload });
      if (bridge) return bridge(path, payload);
      if (path === "/session/delete") return { status: "ok", deleted: true };
      return { status: "ok" };
    },
    addEventListener(type, listener) {
      addTrackedListener(windowListeners, type, listener);
    },
    clearTimeout(id) { timers.delete(id); },
    dispatchEvent() {},
    innerHeight: 800,
    innerWidth: 1200,
    getComputedStyle(element) {
      return { display: element === actionBar ? "flex" : "inline", position: "static" };
    },
    localStorage: {
      getItem: () => null,
      key: () => null,
      length: 0,
      setItem: () => {},
    },
    removeEventListener(type, listener) {
      removeTrackedListener(windowListeners, type, listener);
    },
    setTimeout(callback, delay = 0) {
      const id = ++nextTimerId;
      if (delay > 1000) timers.set(id, { callback, delay });
      else callback();
      return id;
    },
  };
  if (sessionController) window.__codeyCodexSessionController = sessionController;
  if (codexAssets) {
    const scope = { query: null, get: codexAssets.scopeGet, set() {}, watch() {}, when() {} };
    body.__reactFiber$manager = { memoizedState: { scope }, return: null };
    delete codexAssets.scopeGet;
    window.fetch = async (url) => ({ ok: url in codexAssets, text: async () => codexAssets[url].source });
    window.__codeyImportCodexAsset = async (url) => codexAssets[url].module;
  } else if (localManager) {
    const scope = { query: null, get: () => localManager, set() {}, watch() {}, when() {} };
    body.__reactFiber$manager = { memoizedState: { scope }, return: null };
    window.__codeyImportCodexAsset = async () => ({ Registry: class {
      getAll() { return this.scope.get("managers"); }
      getForHostId(hostId) { return this.scope.get("manager", hostId); }
    } });
  }
  if (dispatcher) {
    window.__codeyCodexSignalDispatcher = async (signal, payload) => {
      dispatcherCalls.push({ signal, payload });
      return dispatcher(signal, payload);
    };
  }
  window.window = window;
  const MutationObserver = class {
    observe() {}
  };
  class CustomEvent {
    constructor(type, init) {
      this.type = type;
      this.detail = init?.detail;
    }
  }
  class FakeDate extends Date {
    static now() {
      return now();
    }
  }

  const context = {
    Blob,
    CustomEvent,
    Date: FakeDate,
    Error,
    HTMLElement: FakeElement,
    MutationObserver,
    // Node 22 contexts lack Symbol.dispose; share the host Symbol as the stats tests do.
    Symbol,
    URL,
    URLSearchParams,
    console,
    document,
    location,
    window,
  };
  vm.runInNewContext(source, context);
  const dispatchWindowEvent = (type, init = {}) => {
    let defaultPrevented = false;
    let propagationStopped = false;
    let immediateStopped = false;
    const event = {
      type,
      ...init,
      preventDefault() { defaultPrevented = true; },
      stopPropagation() { propagationStopped = true; },
      stopImmediatePropagation() {
        propagationStopped = true;
        immediateStopped = true;
      },
    };
    for (const listener of windowListeners.get(type) || []) {
      if (immediateStopped) break;
      listener(event);
    }
    return { defaultPrevented, immediateStopped, propagationStopped };
  };
  const dispatchDocumentEvent = (type, init = {}) => {
    for (const listener of documentListeners.get(type) || []) listener({ type, ...init });
  };
  return {
    actionBar,
    dispatchDocumentEvent,
    dispatchWindowEvent,
    archiveButton,
    archiveTooltip,
    actionsFiber,
    hoverCard,
    menuButton,
    menuWrapper,
    pinButton,
    pinWrapper,
    rootFiber,
    bridgeCalls,
    dispatcherCalls,
    reinstall: () => vm.runInNewContext(source, context),
    reloadCalls,
    location,
    fireTimers(delay) {
      for (const [id, timer] of [...timers]) {
        if (timer.delay !== delay) continue;
        timers.delete(id);
        timer.callback();
      }
    },
    document,
    project,
    projectActionButton,
    tasksActionBar,
    tasksOptionsButton,
    tasksSection,
    newTaskButton,
    thread,
    window,
  };
}

for (const withPinButton of [false, true]) {
  test(`keeps injected icons inside the native action rail without tooltip wrappers (pin: ${withPinButton})`, () => {
    const runtime = loadInjection({ directArchiveButton: true, withPinButton });
    const exportButton = runtime.thread.querySelector("[data-codey-session-export]");
    const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
    assert.deepEqual(runtime.actionBar.children, [
      ...(withPinButton ? [runtime.pinButton] : []),
      exportButton,
      runtime.archiveButton,
      deleteButton,
    ]);
    assert.deepEqual(runtime.hoverCard.children, [runtime.actionBar]);
    assert.equal(runtime.actionBar.getAttribute("data-codey-session-action-row"), "true");
    assert.equal(runtime.hoverCard.hasAttribute("data-codey-session-action-row"), false);
  });
}

test("adds Work actions using the current native archive callback and keeps the native menu", () => {
  const calls = [];
  const runtime = loadInjection({ work: true, archiveAction: () => calls.push("old") });
  const { thread, window, actionBar, menuWrapper, pinWrapper, actionsFiber } = runtime;
  const archive = thread.querySelector("[data-codey-session-archive]");
  const exportButton = thread.querySelector("[data-codey-session-export]");
  const deleteButton = thread.querySelector("[data-codey-session-delete]");
  assert.ok(archive, "Work rows need an inline archive action before installing export/delete");
  assert.ok(exportButton);
  assert.ok(deleteButton);
  assert.deepEqual(actionBar.children, [menuWrapper, pinWrapper, exportButton, archive.parentElement, deleteButton]);
  assert.equal(menuWrapper.getAttribute("data-codey-session-menu"), "true");
  assert.equal(runtime.menuButton.parentElement, menuWrapper);

  // A recycled row must use the latest native confirmation callback.
  actionsFiber.memoizedProps = { ...actionsFiber.memoizedProps, archive: () => calls.push("confirmation") };
  archive.click();
  assert.deepEqual(calls, ["confirmation"]);
  window.__codeyInstallSessionActions();
  window.__codeyInstallSessionActions();
  assert.equal(thread.querySelectorAll("[data-codey-session-archive]").length, 1);
  assert.equal(thread.querySelectorAll("[data-codey-session-export]").length, 1);
  assert.equal(thread.querySelectorAll("[data-codey-session-delete]").length, 1);
  deleteButton.click();
  assert.ok(runtime.document.body.querySelector("[role=dialog]"));
  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
});

test("Work archive follows the committed React branch and stops when unavailable", () => {
  const calls = [];
  const runtime = loadInjection({ work: true, archiveAction: () => calls.push("stale") });
  const { thread, window, menuButton, actionsFiber, rootFiber } = runtime;
  const archive = thread.querySelector("[data-codey-session-archive]");
  assert.ok(archive);
  const currentRoot = { stateNode: rootFiber.stateNode };
  rootFiber.stateNode.current = currentRoot;
  const currentActions = { return: currentRoot, memoizedProps: {
    ...actionsFiber.memoizedProps, archive: () => calls.push("current"),
  } };
  menuButton.__reactFiber$test.alternate = { return: currentActions };
  archive.click();
  assert.deepEqual(calls, ["current"]);
  menuButton.setAttribute("aria-busy", "true");
  archive.click();
  assert.deepEqual(calls, ["current"]);
  window.__codeyInstallSessionActions();
  assert.equal(thread.querySelector("[data-codey-session-archive]"), null);
  assert.equal(runtime.menuWrapper.hasAttribute("data-codey-session-menu"), false);
  menuButton.removeAttribute("aria-busy");
  currentActions.memoizedProps.archive = null;
  window.__codeyInstallSessionActions();
  assert.equal(thread.querySelector("[data-codey-session-archive]"), null);
  actionsFiber.return = actionsFiber;
  window.__codeyInstallSessionActions();
  assert.equal(thread.querySelector("[data-codey-session-archive]"), null);
});

test("switching to native inline archive removes Work additions without moving native nodes", () => {
  const runtime = loadInjection({ work: true });
  const { thread, actionBar, archiveButton, window, menuWrapper, pinWrapper } = runtime;
  assert.ok(thread.querySelector("[data-codey-session-archive]"));
  actionBar.appendChild(archiveButton);
  window.__codeyInstallSessionActions();
  assert.equal(thread.querySelector("[data-codey-session-archive]"), null);
  assert.equal(menuWrapper.hasAttribute("data-codey-session-menu"), false);
  assert.deepEqual(actionBar.children, [menuWrapper, pinWrapper,
    thread.querySelector("[data-codey-session-export]"), archiveButton,
    thread.querySelector("[data-codey-session-delete]"),
  ]);
});

test("does not add Work actions without a supported native archive callback", () => {
  const runtime = loadInjection({ work: true, archiveAction: null });
  assert.equal(runtime.thread.querySelector("[data-codey-session-export]"), null);
  assert.equal(runtime.thread.querySelector("[data-codey-session-delete]"), null);
  assert.equal(runtime.menuWrapper.hasAttribute("data-codey-session-menu"), false);
});

test("matches native sidebar actions and deletes after popover confirmation", async () => {
  const events = [];
  const runtime = loadInjection({
    directArchiveButton: true,
    bridge: async (path) => {
      events.push(`bridge:${path}`);
      if (path === "/session/delete") return { status: "ok", deleted: true };
      return { status: "ok" };
    },
    dispatcher: async (signal) => {
      events.push(`signal:${signal}`);
      if (signal === "refresh-recent-conversations-for-host") {
        return new Promise(() => {});
      }
    },
  });
  events.length = 0;
  const exportButton = runtime.thread.querySelector("[data-codey-session-export]");
  const sessionImportButton = runtime.thread.querySelector("[data-codey-session-import]");
  const tasksImportButton = runtime.tasksSection.querySelector("[data-codey-tasks-import]");
  const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
  const importButton = runtime.project.querySelector("[data-codey-project-import]");

  assert.ok(exportButton);
  assert.equal(sessionImportButton, null);
  assert.ok(tasksImportButton);
  assert.ok(deleteButton);
  assert.ok(importButton);
  assert.deepEqual(runtime.actionBar.children, [
    exportButton,
    runtime.archiveButton,
    deleteButton,
  ]);
  assert.deepEqual(runtime.tasksActionBar.children, [
    tasksImportButton,
    runtime.tasksOptionsButton,
    runtime.newTaskButton,
  ]);
  assert.equal(exportButton.getAttribute("aria-label"), "导出会话数据");
  assert.equal(tasksImportButton.getAttribute("aria-label"), "导入会话数据");
  assert.equal(deleteButton.getAttribute("aria-label"), "删除会话");
  assert.equal(importButton.getAttribute("aria-label"), "导入会话数据到此项目");
  assert.equal(exportButton.getAttribute("title"), null);
  assert.equal(tasksImportButton.getAttribute("title"), null);
  assert.equal(deleteButton.getAttribute("title"), null);
  assert.equal(importButton.getAttribute("title"), null);

  deleteButton.click();
  const popover = runtime.document.body.querySelector("[role=dialog]");
  assert.ok(popover);
  assert.match(popover.textContent + popover.children.map((child) => child.textContent).join(""), /待删除会话/);

  popover.querySelector("[data-codey-session-delete-confirm]").click();
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "pending");
  await new Promise((resolve) => setImmediate(resolve));

  const deletion = runtime.bridgeCalls.find((call) => call.path === "/session/delete");
  assert.deepEqual(JSON.parse(JSON.stringify(deletion?.payload)), {
    sessionId: "thread-1",
    title: "待删除会话",
  });
  assert.deepEqual(JSON.parse(JSON.stringify(runtime.dispatcherCalls)), [{
    signal: "unsubscribe-thread-for-host",
    payload: {
      hostId: "local",
      threadId: "thread-1",
    },
  }, {
    signal: "handle-app-server-notification-for-host",
    payload: {
      hostId: "local",
      notification: {
        method: "thread/deleted",
        params: { threadId: "thread-1" },
      },
    },
  }, {
    signal: "refresh-recent-conversations-for-host",
    payload: { hostId: "local" },
  }]);
  assert.deepEqual(events, [
    "signal:unsubscribe-thread-for-host",
    "bridge:/session/delete",
    "signal:handle-app-server-notification-for-host",
    "signal:refresh-recent-conversations-for-host",
  ]);
  assert.equal(
    runtime.document.getElementById("codey-runtime-toast")?.textContent,
    "已删除会话“待删除会话”",
  );
  assert.equal(runtime.thread.parentElement, runtime.document.body);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
});

test("uses AppServerManager cache eviction and deletion notification on current Codex", async () => {
  const events = [];
  const runtime = loadInjection({
    bridge: async (path) => {
      events.push(`bridge:${path}`);
      if (path === "/session/delete") return { status: "ok", deleted: true };
      return { status: "ok" };
    },
    sessionController: {
      kind: "manager",
      async discardConversation(sessionId) {
        events.push(`manager:discard:${sessionId}`);
      },
      async notifyConversationDeleted(sessionId) {
        events.push(`manager:deleted:${sessionId}`);
      },
      async refreshRecentConversations() {
        events.push("manager:refresh");
      },
      async resumeConversation() {},
    },
  });
  events.length = 0;

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body
    .querySelector("[data-codey-session-delete-confirm]")
    .click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(events, [
    "manager:discard:thread-1",
    "bridge:/session/delete",
    "manager:deleted:thread-1",
    "manager:refresh",
  ]);
});

test("discovers the native registry and releases an unloaded persisted session before deletion", async () => {
  const events = [];
  const manager = nativeDeletionManager(events);
  const runtime = loadInjection({
    dispatcher: null, localManager: manager,
    bridge: async (path) => {
      if (path === "/session/delete") { events.push("persist"); return { status: "ok", deleted: true }; }
      return { status: "ok" };
    },
  });
  events.length = 0;
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(events, ["thread/unsubscribe:thread-1", "evict:thread-1", "persist", "notify:thread-1", "refresh"]);
  assert.equal(runtime.window.__codeyCodexSessionController.manager, manager);
});

test("resolves the native manager through its state key when the registry class is not exported", async (t) => {
  const initialUrl = "app://-/assets/app-initial-session-delete.js";
  const sharedUrl = "app://-/assets/app-shared-session-delete.js";
  const registry = "class Okl{getAll(){return this.scope.get(xs)}getForHostId(e){return this.scope.get(QO,e)}}";
  const layouts = {
    exported: (key) => ({
      [initialUrl]: { source: `const QO={};${registry}export{QO as G6n,Pl as a};`, module: { G6n: key, a: () => {} } },
    }),
    imported: (key) => ({
      [initialUrl]: { source: `import{b as QO}from"./app-shared-session-delete.js";${registry}export{Pl as a};`, module: { a: () => {} } },
      [sharedUrl]: { source: "const R={};export{R as b};", module: { b: key } },
    }),
  };
  for (const [layout, assets] of Object.entries(layouts)) await t.test(layout, async () => {
    const events = [];
    const manager = nativeDeletionManager(events);
    const key = {};
    const codexAssets = assets(key);
    codexAssets.scopeGet = (requested, hostId) => {
      if (requested !== key || hostId !== "local") throw new Error("unknown state");
      return manager;
    };
    const runtime = loadInjection({
      dispatcher: null, codexAssets,
      bridge: async (path) => {
        if (path === "/session/delete") { events.push("persist"); return { status: "ok", deleted: true }; }
        return { status: "ok" };
      },
    });
    events.length = 0;
    runtime.thread.querySelector("[data-codey-session-delete]").click();
    runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
    await new Promise((resolve) => setImmediate(resolve));
    assert.deepEqual(events, ["thread/unsubscribe:thread-1", "evict:thread-1", "persist", "notify:thread-1", "refresh"]);
    assert.equal(runtime.window.__codeyCodexSessionController.manager, manager);
  });
});

// Codex 26.1027 keeps AppServerManager in the desktop host process. The page
// holds a Cap'n Web stub of its facade: a Proxy over a function whose prototype
// declares dup/onRpcBroken and whose every other property is an RPC call.
function hostedAppServerStub(handlers, events) {
  const brokenCallbacks = [];
  const prototype = Object.create(Function.prototype, {
    dup: { value() { return this; } },
    onRpcBroken: { value(callback) { brokenCallbacks.push(callback); } },
  });
  const target = function () {};
  Object.setPrototypeOf(target, prototype);
  const stub = new Proxy(target, {
    get(object, property) {
      if (typeof property === "symbol" || property in prototype) return Reflect.get(object, property);
      return (...args) => {
        const pending = Promise.resolve().then(() => {
          if (!handlers[property]) throw new Error(`RPC method ${property} is not exposed`);
          return handlers[property](...args);
        });
        pending[Symbol.dispose] = () => events.push(`dispose:${property}`);
        return pending;
      };
    },
  });
  return { stub, breakConnection: () => brokenCallbacks.forEach((callback) => callback()) };
}

function hostedAppServerAssets(stub) {
  const initialUrl = "app://-/assets/app-initial-session-delete.js";
  // Same shape as the 26.1027 resolver: it returns the host stub, not a manager.
  const resolver = function resolveHostRpc(scope, hostId) {
    const connection = scope.get("connection", hostId);
    if (connection == null) throw new Error(`AppServerManager RPC is unavailable for hostId: ${hostId}`);
    return connection.forHost(hostId);
  };
  return {
    [initialUrl]: { source: "export{resolveHostRpc as a};", module: { a: resolver } },
    scopeGet: (requested, hostId) => {
      if (requested !== "connection" || hostId !== "local") throw new Error("unknown state");
      return { forHost: () => stub };
    },
  };
}

test("deletes through the desktop host session manager RPC stub", async () => {
  const events = [];
  const { stub } = hostedAppServerStub({
    discardConversationFromCache: (id) => { events.push(`discard:${id}`); },
    refreshRecentConversations: () => { events.push("refresh"); return 1; },
  }, events);
  const runtime = loadInjection({
    dispatcher: null, codexAssets: hostedAppServerAssets(stub),
    bridge: async (path) => {
      if (path === "/session/delete") { events.push("persist"); return { status: "ok", deleted: true }; }
      return { status: "ok" };
    },
  });
  events.length = 0;
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(events, [
    "discard:thread-1", "dispose:discardConversationFromCache", "persist",
    "refresh", "dispose:refreshRecentConversations",
    "refresh", "dispose:refreshRecentConversations",
  ]);
  assert.equal(runtime.window.__codeyCodexSessionController.manager, stub);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
  assert.doesNotMatch(runtime.document.getElementById("codey-runtime-toast")?.textContent, /列表同步暂未完成/);
});

test("host session manager release rejection or timeout never deletes", async (t) => {
  for (const outcome of ["reject", "timeout"]) await t.test(outcome, async () => {
    const events = [];
    const { stub } = hostedAppServerStub({
      discardConversationFromCache: (id) => {
        events.push(`discard:${id}`);
        if (outcome === "reject") throw new Error("host unavailable");
        return new Promise(() => {});
      },
      refreshRecentConversations: () => { events.push("refresh"); },
    }, events);
    const runtime = loadInjection({ dispatcher: null, codexAssets: hostedAppServerAssets(stub) });
    events.length = 0;
    runtime.thread.querySelector("[data-codey-session-delete]").click();
    runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
    await new Promise((resolve) => setImmediate(resolve));
    if (outcome === "timeout") {
      runtime.fireTimers(5000);
      await new Promise((resolve) => setImmediate(resolve));
    }
    assert.equal(events.includes("refresh"), false);
    assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
    assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
    assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent,
      outcome === "timeout" ? /释放会话超时/ : /释放会话失败/);
  });
});

test("host session manager serves refresh, deletion and reconcile and is dropped when the RPC breaks", async () => {
  const events = [];
  const { stub, breakConnection } = hostedAppServerStub({
    refreshRecentConversations: () => { events.push("refresh"); },
  }, events);
  const runtime = loadInjection({ dispatcher: null, codexAssets: hostedAppServerAssets(stub) });
  const load = runtime.window.__codeyLoadCodexSessionController;
  assert.equal((await load({ feature: "refresh" })).manager, stub);
  assert.equal(await runtime.window.__codeyRefreshRecentLocalSessions(), true);
  assert.deepEqual(events, ["refresh", "dispose:refreshRecentConversations"]);
  assert.equal((await load({ feature: "deleteMessages" })).manager, stub);
  assert.equal((await load({ requireCompletionReconcile: true })).manager, stub);
  breakConnection();
  assert.equal(runtime.window.__codeyCodexSessionController, null);
});

test("native registry release rejection or timeout never evicts or deletes an old session", async (t) => {
  for (const outcome of ["reject", "timeout"]) await t.test(outcome, async () => {
    const events = [];
    const manager = nativeDeletionManager(events, () => {
      if (outcome === "reject") throw new Error("app-server unavailable");
      return new Promise(() => {});
    });
    const runtime = loadInjection({ dispatcher: null, localManager: manager });
    events.length = 0;
    runtime.thread.querySelector("[data-codey-session-delete]").click();
    runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
    await new Promise((resolve) => setImmediate(resolve));
    if (outcome === "timeout") {
      runtime.fireTimers(5000);
      await new Promise((resolve) => setImmediate(resolve));
    }
    assert.deepEqual(events, ["thread/unsubscribe:thread-1"]);
    assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
    assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
    assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /未执行删除/);
    assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent,
      outcome === "timeout" ? /释放会话超时/ : /释放会话失败/);
  });
});

test("reports unavailable deletion support separately from native release failure", async () => {
  const runtime = loadInjection({ dispatcher: null });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /会话删除接口不可用/);
  assert.doesNotMatch(runtime.document.getElementById("codey-runtime-toast")?.textContent, /尚未释放/);
});

test("disposed sidebar deletion cannot persist after a pending native release", async () => {
  let release;
  const runtime = loadInjection({
    sessionController: {
      kind: "manager",
      discardConversation() { return new Promise((resolve) => { release = resolve; }); },
      async notifyConversationDeleted() { assert.fail("must not notify after disposal"); },
      async refreshRecentConversations() {},
    },
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(release);
  runtime.window.__codeySessionToolsInstall.dispose();
  release();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
  assert.notEqual(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
});

test("late sidebar persistence cannot notify or hide the replacement installation", async () => {
  let release;
  let notifications = 0;
  const runtime = loadInjection({
    bridge: (path) => path === "/session/delete"
      ? new Promise((resolve) => { release = resolve; }) : { status: "ok" },
    sessionController: {
      kind: "manager",
      async discardConversation() {},
      async notifyConversationDeleted() { notifications += 1; },
      async refreshRecentConversations() {},
    },
  });
  const oldButton = runtime.thread.querySelector("[data-codey-session-delete]");
  oldButton.click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.ok(release);
  runtime.window.__codeySessionToolsInstall.dispose();
  runtime.reinstall();
  const button = runtime.thread.querySelector("[data-codey-session-delete]");
  assert.ok(button);
  assert.notEqual(button, oldButton);
  release({ status: "ok", deleted: true });
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(notifications, 0);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
});

test("cancels deletion when a virtualized row changes identity during confirmation", async () => {
  const runtime = loadInjection();
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.thread.setAttribute("data-app-action-sidebar-thread-id", "local:thread-2");
  runtime.thread.setAttribute("data-app-action-sidebar-thread-title", "另一条会话");
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
  assert.equal(runtime.dispatcherCalls.some(({ signal }) => signal === "unsubscribe-thread-for-host"), false);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /重新确认/);
});

test("keeps the confirmed title when the same conversation is renamed", async () => {
  const runtime = loadInjection();
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.thread.setAttribute("data-app-action-sidebar-thread-title", "更新后的标题");
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  const deletion = runtime.bridgeCalls.find(({ path }) => path === "/session/delete");
  assert.equal(deletion?.payload.sessionId, "thread-1");
  assert.equal(deletion?.payload.title, "待删除会话");
});

test("leaves the active conversation before eviction and hard deletion", async () => {
  const events = [];
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path === "/session/delete") {
        events.push("delete");
        return { status: "ok", deleted: true };
      }
      return { status: "ok" };
    },
    dispatcher: async (signal) => {
      if (signal === "unsubscribe-thread-for-host") {
        assert.equal(runtime.thread.getAttribute("data-app-action-sidebar-thread-active"), "false");
        assert.equal(runtime.location.pathname, "/");
        events.push("discard");
      }
    },
  });
  runtime.thread.setAttribute("data-app-action-sidebar-thread-active", "true");
  runtime.location.pathname = "/c/thread-1";
  runtime.newTaskButton.addEventListener("click", () => {
    events.push("navigate");
    runtime.thread.setAttribute("data-app-action-sidebar-thread-active", "false");
    runtime.location.pathname = "/";
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(events, ["navigate", "discard", "delete"]);
  assert.deepEqual(runtime.reloadCalls, []);
});

test("does not evict or delete if navigation leaves the current page on the target", async () => {
  const runtime = loadInjection();
  runtime.thread.setAttribute("data-app-action-sidebar-thread-active", "true");
  runtime.location.pathname = "/c/thread-1";
  // A sidebar update alone does not prove that React finished navigation.
  runtime.newTaskButton.addEventListener("click", () => {
    runtime.thread.setAttribute("data-app-action-sidebar-thread-active", "false");
    runtime.document.body.appendChild(new FakeElement("div", {
      "data-app-action-sidebar-thread-active": "true",
      "data-app-action-sidebar-thread-id": "local:thread-2",
      "data-app-action-sidebar-thread-title": "新选中的会话",
    }));
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
  assert.equal(runtime.dispatcherCalls.some(({ signal }) => signal === "unsubscribe-thread-for-host"), false);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /未执行删除/);
  assert.deepEqual(runtime.reloadCalls, []);
});

test("aborts hard deletion when native unsubscribe rejects or times out", async (t) => {
  for (const outcome of ["reject", "timeout"]) {
    await t.test(outcome, async () => {
      const runtime = loadInjection({
        dispatcher: async (signal) => {
          if (signal !== "unsubscribe-thread-for-host") return;
          if (outcome === "reject") throw new Error("app-server unavailable");
          return new Promise(() => {});
        },
      });
      runtime.thread.querySelector("[data-codey-session-delete]").click();
      runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
      await new Promise((resolve) => setImmediate(resolve));
      if (outcome === "timeout") {
        runtime.fireTimers(5_000);
        await new Promise((resolve) => setImmediate(resolve));
      }

      assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
      assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
      assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /未执行删除/);
      assert.deepEqual(runtime.reloadCalls, []);
    });
  }
});

test("does not delete a conversation reopened while native unsubscribe was pending", async () => {
  let finishUnsubscribe;
  const runtime = loadInjection({
    dispatcher: async (signal) => {
      if (signal !== "unsubscribe-thread-for-host") return;
      return new Promise((resolve) => { finishUnsubscribe = resolve; });
    },
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  runtime.location.pathname = "/c/thread-1";
  finishUnsubscribe();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/delete"), false);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /已重新打开/);
  assert.deepEqual(runtime.reloadCalls, []);
});

test("does not evict the active page if the user returns during a backend deletion", async () => {
  let finishDelete;
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path !== "/session/delete") return { status: "ok" };
      return new Promise((resolve) => { finishDelete = resolve; });
    },
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  runtime.location.pathname = "/c/thread-1";
  finishDelete({ status: "ok", deleted: true });
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
  assert.equal(runtime.dispatcherCalls.some(({ signal }) => signal === "handle-app-server-notification-for-host"), false);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /列表同步暂未完成/);
  assert.deepEqual(runtime.reloadCalls, []);
});

test("does not reload other conversations when post-delete synchronization fails", async () => {
  const runtime = loadInjection({
    dispatcher: async (signal) => {
      if (signal === "unsubscribe-thread-for-host") return;
      throw new Error("renderer synchronization unavailable");
    },
  });
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.bridgeCalls.filter(({ path }) => path === "/session/delete").length, 1);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
  assert.deepEqual(runtime.reloadCalls, []);
  assert.match(runtime.document.getElementById("codey-runtime-toast")?.textContent, /列表同步暂未完成/);
});

test("keeps permanently deleted virtualized sidebar rows hidden for the renderer lifetime", async () => {
  let nowMs = 1_000;
  const runtime = loadInjection({ now: () => nowMs });

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body
    .querySelector("[data-codey-session-delete-confirm]")
    .click();
  await new Promise((resolve) => setImmediate(resolve));

  nowMs += 24 * 60 * 60 * 1000;
  runtime.thread.removeAttribute("data-codey-session-delete-state");

  assert.equal(runtime.window.__codeyPruneDeletedSidebarSessions(runtime.thread), true);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
});

test("restores an optimistically hidden sidebar session when deletion fails", async () => {
  let finishDelete;
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path !== "/session/delete") return { status: "ok" };
      return new Promise((resolve) => {
        finishDelete = resolve;
      });
    },
    dispatcher: async () => {},
  });

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body
    .querySelector("[data-codey-session-delete-confirm]")
    .click();

  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "pending");
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(typeof finishDelete, "function");

  finishDelete({ status: "failed", deleted: false, message: "database is locked" });
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), null);
  assert.equal(runtime.thread.parentElement, runtime.document.body);
  assert.equal(
    runtime.document.getElementById("codey-runtime-toast")?.textContent,
    "删除失败：database is locked",
  );
});

test("deletes a newly created sidebar session by its canonical conversation id", async () => {
  const runtime = loadInjection();
  const conversationId = "019f8339-ddc1-7652-8922-13e2b52d0d00";
  runtime.thread.setAttribute(
    "data-app-action-sidebar-thread-id",
    "local:client-new-thread:temporary-id",
  );
  runtime.thread.__reactFiber$test = {
    memoizedProps: {
      entry: { conversationId },
    },
    pendingProps: null,
    return: null,
  };

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body
    .querySelector("[data-codey-session-delete-confirm]")
    .click();
  await new Promise((resolve) => setImmediate(resolve));

  const deletion = runtime.bridgeCalls.find((call) => call.path === "/session/delete");
  assert.deepEqual(JSON.parse(JSON.stringify(deletion?.payload)), {
    sessionId: conversationId,
    title: "待删除会话",
  });
  assert.equal(runtime.thread.parentElement, runtime.document.body);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
});

test("treats an already missing local thread as deleted without detaching virtualized rows", async () => {
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path === "/session/delete") {
        return { status: "failed", message: "Thread not found in local storage" };
      }
      return { status: "ok" };
    },
    dispatcher: async () => {},
  });

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body
    .querySelector("[data-codey-session-delete-confirm]")
    .click();
  await new Promise((resolve) => setImmediate(resolve));

  const deletion = runtime.bridgeCalls.find((call) => call.path === "/session/delete");
  assert.deepEqual(JSON.parse(JSON.stringify(deletion?.payload)), {
    sessionId: "thread-1",
    title: "待删除会话",
  });
  assert.deepEqual(
    JSON.parse(JSON.stringify(runtime.dispatcherCalls.map(({ signal }) => signal))),
    [
      "unsubscribe-thread-for-host",
      "handle-app-server-notification-for-host",
      "refresh-recent-conversations-for-host",
    ],
  );
  assert.equal(runtime.thread.parentElement, runtime.document.body);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");

  runtime.document.body.appendChild(runtime.thread);
  assert.equal(runtime.window.__codeyPruneDeletedSidebarSessions(runtime.thread), true);
  assert.equal(runtime.thread.parentElement, runtime.document.body);
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
});

test("mounting multiple sidebar thread rows reuses wrapper placement without per-row style recalculations", () => {
  const runtime = loadInjection({ directArchiveButton: true });
  let styleReads = 0;
  runtime.window.getComputedStyle = () => {
    styleReads += 1;
    return { display: "flex", position: "static" };
  };

  const rows = Array.from({ length: 12 }, (_, index) => {
    const row = new FakeElement("div", {
      "data-app-action-sidebar-thread-active": index === 0 ? "true" : "false",
      "data-app-action-sidebar-thread-id": `local:batch-thread-${index}`,
      "data-app-action-sidebar-thread-title": `会话 ${index}`,
    });
    const hoverCard = new FakeElement("div", { class: "contents" });
    const actionBar = new FakeElement("div", { class: "flex" });
    const archiveButton = new FakeElement("button", {
      "aria-label": "归档任务",
      class: "native-thread-action",
    });
    row.appendChild(hoverCard);
    hoverCard.appendChild(actionBar);
    actionBar.appendChild(archiveButton);
    runtime.document.body.appendChild(row);
    runtime.window.__codeyInstallSessionDeleteButtons(row);
    return { actionBar, archiveButton, row };
  });

  assert.equal(styleReads, 0);
  for (const { actionBar, archiveButton, row } of rows) {
    const deleteButton = row.querySelector("[data-codey-session-delete]");
    assert.ok(deleteButton);
    assert.deepEqual(actionBar.children, [archiveButton, deleteButton]);
    assert.equal(actionBar.getAttribute("data-codey-session-action-row"), "true");
  }
});

function appendBrowserWebview(body, conversationId, tabId = "tab-1") {
  const container = new FakeElement("div", {
    "data-browser-sidebar-webview": `${conversationId}:${tabId}`,
  });
  const webview = new FakeElement("webview", {
    "data-browser-sidebar-browser-tab-id": tabId,
    "data-browser-sidebar-conversation-id": conversationId,
    src: "https://localhost:3000",
  });
  webview.src = "https://localhost:3000";
  webview.mutedCalls = [];
  webview.stopped = 0;
  webview.loadedUrls = [];
  webview.setAudioMuted = (muted) => webview.mutedCalls.push(muted);
  webview.stop = () => { webview.stopped += 1; };
  webview.loadURL = (url) => webview.loadedUrls.push(url);
  container.append(webview);
  body.appendChild(container);
  return { container, webview };
}

test("destroys the residual browser webview only for the deleted session", async () => {
  const runtime = loadInjection();
  const target = appendBrowserWebview(runtime.document.body, "thread-1", "tab-a");
  const survivor = appendBrowserWebview(runtime.document.body, "thread-keep", "tab-b");

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  assert.equal(target.container.parentElement, runtime.document.body, "opening the popover must not clean up");
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(target.webview.mutedCalls, [true]);
  assert.equal(target.webview.stopped, 1);
  assert.equal(target.webview.src, "about:blank");
  assert.deepEqual(target.webview.loadedUrls, ["about:blank"]);
  assert.equal(target.webview.parentElement, null);
  assert.equal(target.container.parentElement, null);
  assert.equal(survivor.container.parentElement, runtime.document.body);
  assert.equal(survivor.webview.stopped, 0);
});

test("keeps the browser webview when the session deletion fails", async () => {
  const runtime = loadInjection({
    bridge: async (path) => (
      path === "/session/delete" ? { status: "error", message: "boom" } : { status: "ok" }
    ),
  });
  const target = appendBrowserWebview(runtime.document.body, "thread-1");

  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.equal(target.webview.stopped, 0);
  assert.equal(target.container.parentElement, runtime.document.body);
});

test("blocks IME Enter and Escape during composition and the 60ms window after it", () => {
  let nowMs = 1_000;
  const runtime = loadInjection({ now: () => nowMs });
  const composer = new FakeElement("div", {
    class: "ProseMirror",
    contenteditable: "true",
    role: "textbox",
  });
  runtime.document.body.appendChild(composer);
  const key = (init) => runtime.dispatchWindowEvent("keydown", { target: composer, ...init });

  runtime.dispatchWindowEvent("compositionstart", { target: composer });
  const composingEnter = key({ isComposing: true, key: "Enter", keyCode: 13 });
  assert.equal(composingEnter.defaultPrevented, true);
  assert.equal(composingEnter.immediateStopped, true);
  const composingEscape = key({ isComposing: true, key: "Escape", keyCode: 27 });
  assert.equal(composingEscape.defaultPrevented, true);
  const key229 = key({ code: "Enter", isComposing: false, key: "Process", keyCode: 229 });
  assert.equal(key229.defaultPrevented, true);

  runtime.dispatchWindowEvent("compositionend", { target: composer });
  nowMs += 35;
  const postEndEnter = key({ isComposing: false, key: "Enter", keyCode: 13 });
  assert.equal(postEndEnter.defaultPrevented, true);
  assert.equal(postEndEnter.immediateStopped, true);
  const secondEnter = key({ isComposing: false, key: "Enter", keyCode: 13 });
  assert.equal(secondEnter.defaultPrevented, false);
  assert.equal(secondEnter.propagationStopped, false);

  runtime.dispatchWindowEvent("compositionstart", { target: composer });
  runtime.dispatchWindowEvent("compositionend", { target: composer });
  nowMs += 85;
  const lateEscape = key({ isComposing: false, key: "Escape", keyCode: 27 });
  assert.equal(lateEscape.defaultPrevented, false);
  assert.equal(lateEscape.propagationStopped, false);
});

test("Enter on the dictation Cancel button submits the transcription instead of discarding it", () => {
  const runtime = loadInjection();
  const bar = runtime.document.body.appendChild(new FakeElement("div"));
  const cancelButton = bar.appendChild(new FakeElement("button", { "aria-label": "Cancel" }));
  let cancelClicks = 0;
  cancelButton.addEventListener("click", () => { cancelClicks += 1; });
  const submitButton = bar.appendChild(new FakeElement("button", {
    "aria-busy": "true",
    "aria-label": "Transcribe and send",
  }));
  let submitClicks = 0;
  submitButton.addEventListener("click", () => { submitClicks += 1; });
  runtime.document.activeElement = cancelButton;

  const busyEnter = runtime.dispatchWindowEvent("keydown", {
    key: "Enter",
    keyCode: 13,
    target: cancelButton,
  });
  assert.equal(busyEnter.defaultPrevented, true);
  assert.equal(busyEnter.immediateStopped, true);
  assert.equal(cancelClicks, 0);
  assert.equal(submitClicks, 0, "a busy transcription must not be submitted twice");

  submitButton.setAttribute("aria-busy", "false");
  submitButton.setAttribute("aria-label", "转录并发送");
  const readyEnter = runtime.dispatchWindowEvent("keydown", {
    key: "Enter",
    keyCode: 13,
    target: cancelButton,
  });
  assert.equal(readyEnter.defaultPrevented, true);
  assert.equal(cancelClicks, 0);
  assert.equal(submitClicks, 1);

  const plainEnter = runtime.dispatchWindowEvent("keydown", {
    key: "Enter",
    keyCode: 13,
    target: runtime.document.body,
    shiftKey: true,
  });
  assert.equal(plainEnter.defaultPrevented, false);
});

test("destroys browser webviews of threads removed through the native batch delete dialog", async () => {
  const runtime = loadInjection();
  const keep = appendBrowserWebview(runtime.document.body, "thread-keep", "tab-k");
  const batchA = appendBrowserWebview(runtime.document.body, "batch-1", "tab-1");
  const batchB = appendBrowserWebview(runtime.document.body, "batch-2", "tab-2");
  const dialog = new FakeElement("div", { role: "dialog" });
  dialog.__reactFiber$test = {
    memoizedProps: {},
    return: {
      memoizedProps: {
        threads: [
          { hostId: "local", threadId: "local:batch-1" },
          { hostId: "local", threadId: "batch-2" },
        ],
      },
      type: function DeleteThreadDialog() {},
    },
  };
  const form = dialog.appendChild(new FakeElement("form"));
  const cancelButton = form.appendChild(new FakeElement("button", { type: "button" }));
  cancelButton.textContent = "Cancel";
  form.appendChild(new FakeElement("button", { type: "submit" })).textContent = "Delete";
  runtime.document.body.appendChild(dialog);

  runtime.dispatchDocumentEvent("click", { target: cancelButton });
  dialog.remove();
  await Promise.resolve();
  assert.equal(batchA.container.parentElement, runtime.document.body, "cancel keeps every webview");
  assert.equal(batchB.container.parentElement, runtime.document.body);

  runtime.document.body.appendChild(dialog);
  runtime.dispatchDocumentEvent("submit", { target: form });
  dialog.remove();
  await Promise.resolve();

  assert.equal(batchA.container.parentElement, null);
  assert.equal(batchB.container.parentElement, null);
  assert.equal(batchA.webview.stopped, 1);
  assert.equal(batchB.webview.stopped, 1);
  assert.equal(keep.container.parentElement, runtime.document.body);
  assert.equal(keep.webview.stopped, 0);
});
