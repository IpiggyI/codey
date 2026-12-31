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

  async click(extra = {}) {
    const event = {
      composedPath: () => [this],
      preventDefault() {},
      stopImmediatePropagation() {},
      stopPropagation() {},
      ...extra,
    };
    await Promise.all((this.listeners.get("click") || []).map((listener) => listener(event)));
  }

  dispatch(type) {
    for (const listener of this.listeners.get(type) || []) listener({ type });
  }

  showModal() {
    this.open = true;
  }

  close() {
    this.open = false;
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
  beforeRun,
  bridge,
  disposeBrowserSidebarConversation,
  sharedRuntime,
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
      if (selector === "[data-codey-message-select], [data-codey-session-delete], [data-codey-session-provider]") {
        return body.querySelectorAll(selector);
      }
      if (selector === "button[aria-label], [role=button]") {
        return body.querySelectorAll("button, [role=button]")
          .filter((el) => el.hasAttribute("aria-label") || el.getAttribute("role") === "button");
      }
      if (selector === "[data-browser-sidebar-webview]" || selector === "webview") {
        return body.querySelectorAll(selector);
      }
      return body.querySelectorAll(selector);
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
  if (sharedRuntime) window.__codeySharedRuntime = sharedRuntime;
  window.window = window;
  if (typeof beforeRun === "function") {
    beforeRun({
      actionBar,
      archiveButton,
      archiveTooltip,
      body,
      document,
      hoverCard,
      newTaskButton,
      pinButton,
      project,
      tasksActionBar,
      tasksOptionsButton,
      tasksSection,
      tasksToggle,
      thread,
      window,
    });
  }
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

  const disposedConversations = [];
  const context = {
    __codeyDisposeBrowserSidebarConversation(id) {
      disposedConversations.push(id);
      return disposeBrowserSidebarConversation?.(id);
    },
    Blob,
    atob,
    btoa,
    CustomEvent,
    crypto: { randomUUID: () => "batch-test-id" },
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
    context,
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
    disposedConversations,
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
    const providerButton = runtime.thread.querySelector("[data-codey-session-provider]");
    const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
    assert.deepEqual(runtime.actionBar.children, [
      ...(withPinButton ? [runtime.pinButton] : []),
      exportButton,
      providerButton,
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
  const providerButton = thread.querySelector("[data-codey-session-provider]");
  const deleteButton = thread.querySelector("[data-codey-session-delete]");
  assert.ok(archive, "Work rows need an inline archive action before installing session actions");
  assert.ok(exportButton);
  assert.ok(providerButton);
  assert.ok(deleteButton);
  assert.deepEqual(actionBar.children, [menuWrapper, pinWrapper, exportButton, providerButton, archive.parentElement, deleteButton]);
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
  assert.equal(thread.querySelectorAll("[data-codey-session-provider]").length, 1);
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
    thread.querySelector("[data-codey-session-export]"),
    thread.querySelector("[data-codey-session-provider]"), archiveButton,
    thread.querySelector("[data-codey-session-delete]"),
  ]);
});

test("does not add Work actions without a supported native archive callback", () => {
  const runtime = loadInjection({ work: true, archiveAction: null });
  assert.equal(runtime.thread.querySelector("[data-codey-session-export]"), null);
  assert.equal(runtime.thread.querySelector("[data-codey-session-provider]"), null);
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
  const providerButton = runtime.thread.querySelector("[data-codey-session-provider]");
  const sessionImportButton = runtime.thread.querySelector("[data-codey-session-import]");
  const tasksImportButton = runtime.tasksSection.querySelector("[data-codey-tasks-import]");
  const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
  const importButton = runtime.project.querySelector("[data-codey-project-import]");

  assert.ok(exportButton);
  assert.ok(providerButton);
  assert.equal(sessionImportButton, null);
  assert.ok(tasksImportButton);
  assert.ok(deleteButton);
  assert.ok(importButton);
  assert.deepEqual(runtime.actionBar.children, [
    exportButton,
    providerButton,
    runtime.archiveButton,
    deleteButton,
  ]);
  assert.deepEqual(runtime.tasksActionBar.children, [
    tasksImportButton,
    runtime.tasksOptionsButton,
    runtime.newTaskButton,
  ]);
  assert.equal(exportButton.getAttribute("aria-label"), "导出会话数据");
  assert.equal(providerButton.getAttribute("aria-label"), "迁移模型供应商");
  assert.equal(tasksImportButton.getAttribute("aria-label"), "导入会话数据");
  assert.equal(deleteButton.getAttribute("aria-label"), "删除会话");
  assert.equal(importButton.getAttribute("aria-label"), "导入会话数据到此项目");
  assert.equal(exportButton.getAttribute("title"), null);
  assert.equal(providerButton.getAttribute("title"), null);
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

test("batch export uses the current installation and selects only matching local rows", async () => {
  const runtime = loadInjection({
    beforeRun({ window, body }) {
      window.showDirectoryPicker = async () => {};
      for (const [id, host, title] of [
        ["thread-1", "local", "重复会话"],
        ["local:thread-2", "local", "另一个项目"],
        ["thread-3", "ssh:other", "远程主机"],
        ["remote:thread-4", "", "远端任务"],
        ["client-new-thread:draft", "local", "草稿"],
      ]) {
        body.appendChild(new FakeElement("div", {
          "data-app-action-sidebar-thread-id": id,
          "data-app-action-sidebar-thread-title": title,
          "data-app-action-sidebar-thread-host-id": host,
        }));
      }
    },
  });
  const button = runtime.tasksSection.querySelector("[data-codey-batch-export]");
  assert.ok(button);
  runtime.window.__codeySessionToolsInstall.dispose();
  vm.runInContext(source, runtime.context);
  await button.click();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  const rows = dialog.querySelectorAll("label");
  assert.equal(rows.length, 2);
  const search = dialog.querySelector("input");
  search.value = "项目";
  search.dispatchEvent({ type: "input" });
  assert.deepEqual(rows.map((row) => row.hidden), [true, false]);
  await dialog.querySelector("button").click();
  assert.deepEqual(rows.map((row) => row.querySelector("input").checked), [false, true]);
  runtime.window.__codeySessionToolsInstall.dispose();
  assert.equal(runtime.document.body.querySelector("#codey-batch-export"), null);
});

test("batch export lists loaded local sessions and streams selected files sequentially", async () => {
  const bridgePaths = [];
  const written = [];
  const runtime = loadInjection({
    bridge: async (path) => {
      bridgePaths.push(path);
      if (path === "/session/export/start") {
        return { status: "ready", transferId: "transfer-1", filename: "session.json", size: 4 };
      }
      if (path === "/session/export/chunk") {
        return { status: "ok", offset: 0, nextOffset: 4, data: "dGVzdA==", done: true };
      }
      return { status: "ok" };
    },
  });
  const localSecond = new FakeElement("div", {
    "data-app-action-sidebar-thread-id": "local:session-2",
    "data-app-action-sidebar-thread-title": "第二条会话",
  });
  runtime.document.body.appendChild(localSecond);
  const remote = new FakeElement("div", {
    "data-app-action-sidebar-thread-id": "remote:session-2",
    "data-app-action-sidebar-thread-title": "远端会话",
    "data-app-action-sidebar-thread-kind": "remote",
  });
  runtime.document.body.appendChild(remote);
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return {
                async write(bytes) { written.push([...bytes]); },
                async close() {},
                async abort() {},
              };
            },
          };
        },
      };
    },
  });

  runtime.window.__codeySessionToolsInstall.openBatchExport();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  assert.ok(dialog);
  const rows = dialog.querySelectorAll("label");
  assert.equal(rows.length, 2, "remote rows are excluded from local export");
  const selectAll = dialog.querySelectorAll("button")[0];
  await selectAll.click();
  const save = dialog.querySelectorAll("button").at(-1);
  await save.click();

  assert.deepEqual(
    bridgePaths.filter((path) => path === "/session/export/start"),
    ["/session/export/start", "/session/export/start"],
    dialog.querySelector('[role="status"]').textContent,
  );
  assert.deepEqual(written, [
    [116, 101, 115, 116],
    [116, 101, 115, 116],
  ]);
  assert.equal(bridgePaths.filter((path) => path === "/session/export/finish").length, 2);
  assert.deepEqual(bridgePaths.filter((path) => path.startsWith("/session/export/")), [
    "/session/export/start", "/session/export/chunk", "/session/export/finish",
    "/session/export/start", "/session/export/chunk", "/session/export/finish",
  ]);
  assert.equal(dialog.querySelector("section").querySelector("p").hidden, true);
  assert.equal(save.disabled, true);
});

test("batch export cleans partial files, aborts transfer on failure, and allows retrying failed items", async () => {
  const bridgeCalls = [];
  const removedEntries = [];
  let writerAborts = 0;
  let secondAttempts = 0;
  const runtime = loadInjection({
    bridge: async (path, payload) => {
      bridgeCalls.push({ path, payload });
      if (path === "/session/export/start") {
        const sid = payload.sessionId;
        return { status: "ready", transferId: `tx-${sid}`, filename: `${sid}.json`, size: 4 };
      }
      if (path === "/session/export/chunk") {
        if (payload.transferId === "tx-session-2") {
          secondAttempts += 1;
          if (secondAttempts === 1) {
            throw new Error("simulated chunk failure");
          }
        }
        return { status: "ok", offset: 0, nextOffset: 4, data: "dGVzdA==", done: true };
      }
      return { status: "ok" };
    },
  });
  runtime.document.body.appendChild(
    new FakeElement("div", {
      "data-app-action-sidebar-thread-id": "local:session-2",
      "data-app-action-sidebar-thread-title": "第二条会话",
    }),
  );
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return {
                async write() {},
                async close() {},
                async abort() { writerAborts += 1; },
              };
            },
          };
        },
        async removeEntry(name) {
          removedEntries.push(name);
        },
      };
    },
  });

  runtime.window.__codeySessionToolsInstall.openBatchExport();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  assert.ok(dialog);
  const selectAll = dialog.querySelectorAll("button")[0];
  await selectAll.click();
  const save = dialog.querySelectorAll("button").at(-1);
  await save.click();

  assert.equal(writerAborts, 1, "failed item writable should be aborted");
  assert.deepEqual(removedEntries, ["2-session-2.json"], "partial file should be removed");
  assert.deepEqual(
    bridgeCalls.filter((c) => c.path === "/session/export/abort").map((c) => c.payload.transferId),
    ["tx-session-2"],
  );
  const checkboxes = dialog.querySelectorAll("label").map((row) => row.querySelector("input"));
  assert.equal(checkboxes[0].checked, false, "saved item should be unchecked");
  assert.equal(checkboxes[1].checked, true, "failed item should remain checked for retry");

  await save.click();
  assert.equal(bridgeCalls.filter((c) => c.path === "/session/export/finish").length, 2);
});

test("batch export keeps a committed file when temporary transfer cleanup fails", async () => {
  const actions = [];
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path === "/session/export/start") {
        return { status: "ready", transferId: "tx", filename: "done.json", size: 4 };
      }
      if (path === "/session/export/chunk") {
        return { status: "ok", offset: 0, nextOffset: 4, data: "dGVzdA==", done: true };
      }
      if (!path.startsWith("/session/export/")) return { status: "ok" };
      actions.push(path);
      if (path === "/session/export/finish") throw new Error("lost response");
      return { status: "failed", message: "permission denied" };
    },
  });
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return { async write() {}, async close() { actions.push("close"); } };
            },
          };
        },
        async removeEntry() { actions.push("remove file"); },
      };
    },
    async removeEntry() { actions.push("remove folder"); },
  });
  runtime.window.__codeySessionToolsInstall.openBatchExport(runtime.thread);
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  const save = dialog.querySelectorAll("button").at(-1);
  await save.click();
  assert.deepEqual(actions, ["close", "/session/export/finish", "/session/export/abort"]);
  assert.match(dialog.querySelector("small").textContent, /已保存.*清理失败.*permission denied/);
  assert.equal(dialog.querySelector("label").querySelector("input").checked, false);
  assert.equal(save.disabled, true);
});

test("batch export removes the destination folder when every item fails", async () => {
  const removedFolders = [];
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path === "/session/export/start") {
        return { status: "ready", transferId: "tx-failed", filename: "failed.json", size: 4 };
      }
      if (path === "/session/export/chunk") throw new Error("simulated export failure");
      return { status: "ok" };
    },
  });
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return {
                async write() {},
                async close() {},
                async abort() {},
              };
            },
          };
        },
        async removeEntry() {},
      };
    },
    async removeEntry(name) {
      removedFolders.push(name);
    },
  });

  runtime.window.__codeySessionToolsInstall.openBatchExport();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  await dialog.querySelectorAll("button")[0].click();
  await dialog.querySelectorAll("button").at(-1).click();

  assert.equal(removedFolders.length, 1);
  assert.match(removedFolders[0], /^Codey-\d{4}-\d{2}-\d{2}-batch-test-id$/);
});

test("batch export reports when an all-failed destination folder cannot be removed", async () => {
  const runtime = loadInjection({
    bridge: async (path) => {
      if (path === "/session/export/start") {
        return { status: "ready", transferId: "tx-failed", filename: "failed.json", size: 4 };
      }
      if (path === "/session/export/chunk") throw new Error("simulated export failure");
      return { status: "ok" };
    },
  });
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return { async write() {}, async close() {}, async abort() {} };
            },
          };
        },
        async removeEntry() {},
      };
    },
    async removeEntry() {
      throw new Error("simulated folder cleanup failure");
    },
  });

  runtime.window.__codeySessionToolsInstall.openBatchExport();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  await dialog.querySelectorAll("button")[0].click();
  await dialog.querySelectorAll("button").at(-1).click();

  assert.equal(
    dialog.querySelector('[role="status"]').textContent,
    "导出全部失败，导出文件夹未能自动清理",
  );
});

test("batch export preserves a directory picker error in the dialog status", async () => {
  const runtime = loadInjection();
  runtime.window.showDirectoryPicker = async () => {
    throw new Error("simulated directory permission failure");
  };

  runtime.window.__codeySessionToolsInstall.openBatchExport();
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  await dialog.querySelectorAll("button")[0].click();
  await dialog.querySelectorAll("button").at(-1).click();

  assert.equal(
    dialog.querySelector('[role="status"]').textContent,
    "simulated directory permission failure",
  );
});

test("batch export opens via Shift+click and stops active work and removes dialog on dispose", async () => {
  const startedIds = [];
  const actions = [];
  let signalRead;
  const reading = new Promise((resolve) => { signalRead = resolve; });
  let releaseChunk;
  const chunkGate = new Promise((resolve) => { releaseChunk = resolve; });
  const runtime = loadInjection({
    bridge: async (path, payload) => {
      if (path === "/session/export/start") {
        startedIds.push(payload.sessionId);
        return { status: "ready", transferId: `tx-${payload.sessionId}`, filename: `${payload.sessionId}.json`, size: 4 };
      }
      if (path === "/session/export/chunk") {
        signalRead();
        await chunkGate;
        return { status: "ok", offset: 0, nextOffset: 4, data: "dGVzdA==", done: true };
      }
      return { status: "ok" };
    },
  });
  runtime.document.body.appendChild(
    new FakeElement("div", {
      "data-app-action-sidebar-thread-id": "local:session-2",
      "data-app-action-sidebar-thread-title": "第二条会话",
    }),
  );
  runtime.window.showDirectoryPicker = async () => ({
    async getDirectoryHandle() {
      return {
        async getFileHandle(name) {
          return {
            name,
            async createWritable() {
              return {
                async write() { actions.push("write"); },
                async close() { actions.push("close"); },
                async abort() { actions.push("abort"); },
              };
            },
          };
        },
        async removeEntry() { actions.push("remove file"); },
      };
    },
    async removeEntry() { actions.push("remove folder"); },
  });

  const exportBtn = runtime.thread.querySelector("[data-codey-session-export]");
  await exportBtn.click({ shiftKey: true });
  const dialog = runtime.document.body.querySelector("#codey-batch-export");
  assert.ok(dialog, "Shift+click on single export button should open batch export dialog");
  const selectAll = dialog.querySelectorAll("button")[0];
  await selectAll.click();
  const save = dialog.querySelectorAll("button").at(-1);
  const savePromise = save.click();
  await reading;

  runtime.window.__codeySessionToolsInstall.dispose();
  assert.equal(runtime.document.body.querySelector("#codey-batch-export"), null, "dispose removes dialog");
  releaseChunk();
  await savePromise;
  assert.deepEqual(startedIds, ["thread-1"], "dispose stops queue before starting second item");
  assert.deepEqual(actions, ["abort", "remove file", "remove folder"]);
  assert.ok(runtime.bridgeCalls.some(({ path }) => path === "/session/export/abort"));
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

test("blocks migration after deletion even when the original row remains mounted", async () => {
  const runtime = loadInjection({
    bridge: async (path, { sessionId }) => {
      if (path === "/session/provider/inspect") return {
        status: "ok", sessionId, sourceProvider: "old", sourceConfigured: true, model: null,
        supported: true, targets: [{ providerId: "new", label: "新服务" }],
      };
      return { status: "ok", deleted: path === "/session/delete" };
    },
  });
  runtime.thread.querySelector("[data-codey-session-provider]").click();
  await new Promise((resolve) => setImmediate(resolve));
  const dialog = runtime.document.body.querySelector("dialog");
  const select = dialog.querySelector("select");
  select.value = "new";
  select.dispatch("change");
  const confirm = dialog.querySelectorAll("button").at(-1);
  assert.equal(confirm.disabled, false);
  runtime.thread.querySelector("[data-codey-session-delete]").click();
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(runtime.thread.getAttribute("data-codey-session-delete-state"), "deleted");
  assert.ok(runtime.thread.isConnected);
  await confirm.click();
  assert.match(dialog.querySelector("[role=status]").textContent, /会话已删除/);
  assert.equal(runtime.bridgeCalls.some(({ path }) => path === "/session/provider/migrate"), false);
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

function appendBrowserWebview(body, conversationId, tabId = "tab-1", { tagContainer = false } = {}) {
  const container = new FakeElement("div", tagContainer
    ? { "data-browser-sidebar-conversation-id": conversationId }
    : {});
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
  assert.equal(target.webview.parentElement, target.container, "opening the popover must not clean up");
  runtime.document.body.querySelector("[data-codey-session-delete-confirm]").click();
  await new Promise((resolve) => setImmediate(resolve));

  assert.deepEqual(target.webview.mutedCalls, [true]);
  assert.equal(target.webview.stopped, 1);
  assert.equal(target.webview.src, "about:blank");
  assert.deepEqual(target.webview.loadedUrls, ["about:blank"]);
  assert.equal(target.webview.parentElement, null);
  assert.equal(target.webview.parentElement, null);
  assert.equal(survivor.webview.parentElement, survivor.container);
  assert.equal(survivor.webview.stopped, 0);
  assert.deepEqual(runtime.disposedConversations, ["thread-1"]);
});

test("cleanupDeletedSessionWebviews purges internal browser sidebar state for normalized conversation ids even when DOM webview is absent or hook throws", () => {
  const runtime = loadInjection({
    disposeBrowserSidebarConversation(id) {
      if (id === "conv-throw") throw new Error("sidebar store error");
    },
  });
  const mountedBrowser = appendBrowserWebview(runtime.document.body, "conv-mounted", "tab-1");
  const survivorBrowser = appendBrowserWebview(runtime.document.body, "conv-keep", "tab-2");

  assert.equal(runtime.window.__codeyCleanupDeletedSessionWebviews(["", "   ", null]), 0);
  assert.deepEqual(runtime.disposedConversations, []);

  const removedCount = runtime.window.__codeyCleanupDeletedSessionWebviews([
    "local:conv-throw",
    "local:conv-mounted",
    "conv-mounted",
    "local:conv-headless",
  ]);

  assert.equal(removedCount, 1);
  assert.equal(mountedBrowser.webview.stopped, 1);
  assert.equal(mountedBrowser.webview.parentElement, null);
  assert.equal(survivorBrowser.webview.parentElement, survivorBrowser.container);
  assert.deepEqual(runtime.disposedConversations, [
    "conv-throw",
    "conv-mounted",
    "conv-headless",
  ]);
});

test("cleanupDeletedSessionWebviews removes a container only when it carries the conversation marker and holds no other conversation", () => {
  const runtime = loadInjection();
  const tagged = appendBrowserWebview(runtime.document.body, "conv-tagged", "tab-1", { tagContainer: true });
  const untagged = appendBrowserWebview(runtime.document.body, "conv-untagged", "tab-2");
  const survivor = appendBrowserWebview(runtime.document.body, "conv-keep", "tab-3", { tagContainer: true });
  // 同一个容器里还有其他会话的 webview 时，容器和那个 webview 必须保留。
  const shared = appendBrowserWebview(runtime.document.body, "conv-shared-a", "tab-4", { tagContainer: true });
  const sharedOther = appendBrowserWebview(runtime.document.body, "conv-shared-b", "tab-5");
  shared.container.append(sharedOther.webview);

  runtime.window.__codeyCleanupDeletedSessionWebviews([
    "conv-tagged",
    "conv-untagged",
    "conv-shared-a",
  ]);

  assert.equal(tagged.webview.parentElement, null);
  assert.equal(tagged.container.parentElement, null, "a container carrying the marker is removed with its webview");
  assert.equal(untagged.webview.parentElement, null);
  assert.equal(untagged.container.parentElement, runtime.document.body, "an unmarked container is left to Codex");
  assert.equal(survivor.webview.parentElement, survivor.container);
  assert.equal(shared.webview.parentElement, null);
  assert.equal(sharedOther.webview.parentElement, shared.container);
  assert.equal(sharedOther.webview.stopped, 0);
  assert.equal(shared.container.parentElement, runtime.document.body);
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

test("ordinary Enter skips unrelated buttons and leaves native recording handlers in charge", () => {
  const runtime = loadInjection();
  const { body } = runtime.document;
  let inspections = 0;
  for (let i = 0; i < 300; i += 1) {
    const button = body.appendChild(new FakeElement("button", { "aria-label": `action ${i}` }));
    Object.defineProperty(button, "__reactFiber$test", {
      enumerable: true, get() { inspections += 1; return null; },
    });
  }
  const composer = body.appendChild(new FakeElement("textarea"));
  const enter = (target) => runtime.dispatchWindowEvent("keydown", { key: "Enter", target });
  assert.equal(enter(composer).defaultPrevented, false);
  assert.equal(inspections, 0);

  const bar = body.appendChild(new FakeElement("div", { "data-dictation-recording-controls": "" }));
  bar.__reactFiber$test = { memoizedProps: {}, return: { memoizedProps: { sendButton: {}, onSubmitRecording() {} } } };
  bar.appendChild(new FakeElement("button", { "data-dictation-button": "dictating" }));
  const send = bar.appendChild(new FakeElement("button", { "aria-busy": "false", "aria-label": "Transcribe and send" }));
  let clicks = 0;
  send.addEventListener("click", () => { clicks += 1; });
  assert.equal(enter(bar).defaultPrevented, false);
  assert.equal(enter(composer).defaultPrevented, false);
  assert.equal(clicks, 0);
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
  const batchB = appendBrowserWebview(runtime.document.body, "batch-2", "tab-2", { tagContainer: true });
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
  assert.equal(batchA.webview.parentElement, batchA.container, "cancel keeps every webview");
  assert.equal(batchB.webview.parentElement, batchB.container);

  runtime.document.body.appendChild(dialog);
  runtime.dispatchDocumentEvent("submit", { target: form });
  dialog.remove();
  await Promise.resolve();

  assert.equal(batchA.webview.parentElement, null);
  assert.equal(batchB.webview.parentElement, null);
  assert.equal(batchB.container.parentElement, null, "a container carrying the conversation marker goes with its webview");
  assert.equal(batchA.webview.stopped, 1);
  assert.equal(batchB.webview.stopped, 1);
  assert.equal(keep.webview.parentElement, keep.container);
  assert.equal(keep.webview.stopped, 0);
});

// 夹具默认走带提示层的归档按钮；这组按钮定位测试显式使用直接归档的行布局。
const loadDirectInjection = (options = {}) => loadInjection({ directArchiveButton: true, ...options });

test("findArchiveControl installs export and delete buttons in zh-TW/zh-HK (including unarchive titles mentioning pin) without matching Pin", () => {
  for (const [pinLabel, archiveLabel] of [
    ["釘選對話", "封存對話"],
    ["固定對話", "取消封存 釘選功能測試"],
  ]) {
    const runtime = loadDirectInjection({
      withPinButton: true,
      beforeRun({ archiveButton, pinButton }) {
        pinButton.setAttribute("aria-label", pinLabel);
        archiveButton.setAttribute("aria-label", archiveLabel);
      },
    });
    const exportButton = runtime.thread.querySelector("[data-codey-session-export]");
    const providerButton = runtime.thread.querySelector("[data-codey-session-provider]");
    const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
    assert.ok(exportButton, `expected export button for "${archiveLabel}"`);
    assert.ok(deleteButton, `expected delete button for "${archiveLabel}"`);
    assert.deepEqual(runtime.actionBar.children, [
      runtime.pinButton,
      exportButton,
      providerButton,
      runtime.archiveButton,
      deleteButton,
    ]);
  }
});

test("findArchiveControl identifies Archive in arbitrary locales via semantic attributes, 545555 ep Fiber, archived actions Fiber, and intl message IDs without leaking TaskRowLayout.onArchive onto Pin", () => {
  // 1. Real 545555 TaskRowLayout + ifdJ.z (Pin) + ep (Archive) Fiber structure in Japanese.
  const fiberRuntime = loadDirectInjection({
    withPinButton: true,
    beforeRun({ archiveButton, pinButton, thread }) {
      pinButton.setAttribute("aria-label", "チャットを固定");
      archiveButton.setAttribute("aria-label", "チャットをアーカイブ");
      const taskRowLayoutFiber = {
        memoizedProps: {
          archiveAriaLabel: "チャットをアーカイブ",
          dataAttributes: { "data-app-action-sidebar-thread-row": "" },
          indicatorHoverNode: {},
          onArchive: () => {},
          statusState: { type: "idle" },
        },
        return: null,
        stateNode: null,
      };
      const threadDomFiber = {
        memoizedProps: {},
        return: taskRowLayoutFiber,
        stateNode: thread,
      };
      // Pin button sits inside ifdJ.z ({ isPinned, onPin, onUnpin }) below TaskRowLayout.
      pinButton.__reactFiber$test = {
        memoizedProps: { "aria-label": "チャットを固定" },
        return: {
          memoizedProps: { isPinned: false, onPin: () => {}, onUnpin: () => {} },
          return: threadDomFiber,
        },
      };
      // Archive button sits inside ep ({ onArchive, archiveAriaLabel, useStableTrailingRail }).
      archiveButton.__reactFiber$test = {
        memoizedProps: { "aria-label": "チャットをアーカイブ" },
        return: {
          memoizedProps: { className: "trailing" },
          return: {
            memoizedProps: {
              archiveAriaLabel: "チャットをアーカイブ",
              onArchive: () => {},
              useStableTrailingRail: true,
            },
            return: threadDomFiber,
          },
        },
      };
    },
  });
  assert.deepEqual(fiberRuntime.actionBar.children, [
    fiberRuntime.pinButton,
    fiberRuntime.thread.querySelector("[data-codey-session-export]"),
    fiberRuntime.thread.querySelector("[data-codey-session-provider]"),
    fiberRuntime.archiveButton,
    fiberRuntime.thread.querySelector("[data-codey-session-delete]"),
  ]);

  // 2. Archived row gBBY.q actions Fiber (`thread-unarchive-action`) in German.
  const unarchiveRuntime = loadDirectInjection({
    beforeRun({ archiveButton }) {
      archiveButton.setAttribute("aria-label", "Chat wiederherstellen");
      archiveButton.__reactFiber$test = {
        key: "thread-unarchive-action",
        memoizedProps: { "aria-label": "Chat wiederherstellen" },
        return: {
          memoizedProps: {
            actions: [
              { id: "thread-unarchive-action", ariaLabel: "Chat wiederherstellen", onClick: () => {} },
            ],
          },
          return: null,
        },
      };
    },
  });
  assert.ok(unarchiveRuntime.thread.querySelector("[data-codey-session-export]"));
  assert.ok(unarchiveRuntime.thread.querySelector("[data-codey-session-provider]"));
  assert.ok(unarchiveRuntime.thread.querySelector("[data-codey-session-delete]"));

  // 3. Semantic attribute (`data-testid`) and shared runtime intl ID (`sidebarElectron.archiveThread`).
  const attrRuntime = loadDirectInjection({
    withPinButton: true,
    beforeRun({ archiveButton, pinButton }) {
      pinButton.setAttribute("aria-label", "Anheften");
      archiveButton.setAttribute("aria-label", "Archivieren");
      archiveButton.setAttribute("data-testid", "archive-thread");
    },
  });
  assert.deepEqual(attrRuntime.actionBar.children, [
    attrRuntime.pinButton,
    attrRuntime.thread.querySelector("[data-codey-session-export]"),
    attrRuntime.thread.querySelector("[data-codey-session-provider]"),
    attrRuntime.archiveButton,
    attrRuntime.thread.querySelector("[data-codey-session-delete]"),
  ]);

  const intlRuntime = loadDirectInjection({
    withPinButton: true,
    sharedRuntime: {
      reactInternalGraphIncludes(element, predicate) {
        return element.getAttribute("aria-label") === "Archivieren"
          && predicate("sidebarElectron.archiveThread");
      },
    },
    beforeRun({ archiveButton, pinButton }) {
      pinButton.setAttribute("aria-label", "Anheften");
      archiveButton.setAttribute("aria-label", "Archivieren");
    },
  });
  assert.deepEqual(intlRuntime.actionBar.children, [
    intlRuntime.pinButton,
    intlRuntime.thread.querySelector("[data-codey-session-export]"),
    intlRuntime.thread.querySelector("[data-codey-session-provider]"),
    intlRuntime.archiveButton,
    intlRuntime.thread.querySelector("[data-codey-session-delete]"),
  ]);
});

test("findArchiveControl supports safe trailing action-slot fallback in arbitrary locales and rejects Pin-only, Confirm, and menu buttons", () => {
  // Trailing action slot (545555 `q` / `ep` structure) with Japanese label and no Fiber.
  const trailingRuntime = loadDirectInjection({
    beforeRun({ actionBar, archiveButton, thread }) {
      actionBar.setAttribute(
        "class",
        "actionSlot-abc123 absolute end-0 top-0 z-10 flex items-center justify-end group-hover:opacity-100",
      );
      archiveButton.setAttribute("aria-label", "チャットをアーカイブ");
      const leadingPinSlot = new FakeElement("div", { class: "flex w-4 shrink-0 items-center justify-center" });
      const leadingPin = new FakeElement("button", { "aria-label": "チャットを固定" });
      leadingPinSlot.appendChild(leadingPin);
      thread.insertBefore(leadingPinSlot, thread.children[0]);
    },
  });
  assert.ok(trailingRuntime.thread.querySelector("[data-codey-session-export]"));
  assert.ok(trailingRuntime.thread.querySelector("[data-codey-session-provider]"));
  assert.ok(trailingRuntime.thread.querySelector("[data-codey-session-delete]"));
  assert.deepEqual(trailingRuntime.actionBar.children, [
    trailingRuntime.thread.querySelector("[data-codey-session-export]"),
    trailingRuntime.thread.querySelector("[data-codey-session-provider]"),
    trailingRuntime.archiveButton,
    trailingRuntime.thread.querySelector("[data-codey-session-delete]"),
  ]);

  // Row with ONLY a Pin button, Confirm button, or dropdown menu trigger must NOT inject export/delete.
  for (const setupNonArchive of [
    ({ actionBar, archiveButton }) => {
      archiveButton.remove();
      const pinOnly = new FakeElement("button", { "aria-label": "チャットを固定" });
      pinOnly.__reactFiber$test = {
        memoizedProps: {},
        return: { memoizedProps: { isPinned: true, onPin: () => {}, onUnpin: () => {} }, return: null },
      };
      actionBar.appendChild(pinOnly);
    },
    ({ actionBar, archiveButton }) => {
      actionBar.setAttribute("class", "actionSlot-abc123 absolute end-0 top-0 flex justify-end group-hover:opacity-100");
      archiveButton.setAttribute("aria-label", "確認");
      archiveButton.textContent = "確認";
    },
    ({ actionBar, archiveButton }) => {
      actionBar.setAttribute("class", "actionSlot-abc123 absolute end-0 top-0 flex justify-end group-hover:opacity-100");
      archiveButton.setAttribute("aria-label", "オプション");
      archiveButton.setAttribute("aria-haspopup", "menu");
    },
  ]) {
    const runtime = loadDirectInjection({ beforeRun: setupNonArchive });
    assert.equal(runtime.thread.querySelector("[data-codey-session-export]"), null);
    assert.equal(runtime.thread.querySelector("[data-codey-session-provider]"), null);
    assert.equal(runtime.thread.querySelector("[data-codey-session-delete]"), null);
  }
});

test("findArchiveControl handles real Codex 364303 eV -> 134057 M.q Fiber trees across all pin/menu/retainArchive combinations", () => {
  // Helper mirroring Codex 364303 `eV` -> 134057 `M.q` -> Tooltip (with key=action.id) -> Button -> <button>.
  const attachEvButtonFiber = (button, { key = null, tooltipWraps = 2, mqFiber, ekProps = null }) => {
    let parent = mqFiber;
    if (ekProps) {
      parent = { memoizedProps: ekProps, return: mqFiber };
    } else if (key) {
      parent = { key, memoizedProps: { content: button.getAttribute("aria-label") }, return: mqFiber };
      for (let i = 1; i < tooltipWraps; i += 1) {
        parent = { memoizedProps: { asChild: true }, return: parent };
      }
    }
    button.__reactFiber$test = {
      memoizedProps: { "aria-label": button.getAttribute("aria-label") },
      return: {
        memoizedProps: { size: "3xs", uniform: true },
        return: parent,
      },
    };
  };

  // (a) pinAction + archive (trailingAction: null) in BOTH EN and Japanese (and with archiveAriaLabel omitted like eH):
  //     must pick thread-primary-action and NEVER mount beside thread-pin-action.
  for (const scenario of [
    { pinLabel: "Pin chat", archiveLabel: "Archive chat", archiveAriaLabel: "Archive chat", withKeys: true },
    { pinLabel: "チャットを固定", archiveLabel: "チャットをアーカイブ", archiveAriaLabel: "チャットをアーカイブ", withKeys: true },
    { pinLabel: "チャットを固定", archiveLabel: "チャットをアーカイブ", archiveAriaLabel: undefined, withKeys: true },
    { pinLabel: "チャットを固定", archiveLabel: "チャットをアーカイブ", archiveAriaLabel: "チャットをアーカイブ", withKeys: false },
  ]) {
    const runtime = loadDirectInjection({
      withPinButton: true,
      beforeRun({ archiveButton, pinButton, thread }) {
        pinButton.setAttribute("aria-label", scenario.pinLabel);
        archiveButton.setAttribute("aria-label", scenario.archiveLabel);
        const evFiber = {
          memoizedProps: {
            archive: () => {},
            archiveAriaLabel: scenario.archiveAriaLabel,
            getMenuItems: undefined,
            pinAction: { ariaLabel: scenario.pinLabel, isPinned: false, save: async () => {} },
            primaryAction: undefined,
            retainArchiveAction: false,
          },
          return: { memoizedProps: {}, return: null, stateNode: thread },
        };
        const mqFiber = {
          memoizedProps: {
            actions: [
              { id: "thread-pin-action", ariaLabel: scenario.pinLabel, onClick: () => {} },
              { id: "thread-primary-action", ariaLabel: scenario.archiveLabel, onClick: () => {} },
            ],
            leadingAction: null,
            trailingAction: null,
          },
          return: evFiber,
        };
        attachEvButtonFiber(pinButton, {
          key: scenario.withKeys ? "thread-pin-action" : null,
          mqFiber,
        });
        attachEvButtonFiber(archiveButton, {
          key: scenario.withKeys ? "thread-primary-action" : null,
          tooltipWraps: 4,
          mqFiber,
        });
      },
    });
    const exportButton = runtime.thread.querySelector("[data-codey-session-export]");
    const providerButton = runtime.thread.querySelector("[data-codey-session-provider]");
    const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
    assert.ok(exportButton, `expected export button in eV combo (a) (${scenario.archiveLabel})`);
    assert.ok(deleteButton, `expected delete button in eV combo (a) (${scenario.archiveLabel})`);
    assert.deepEqual(runtime.actionBar.children, [
      runtime.pinButton,
      exportButton,
      providerButton,
      runtime.archiveButton,
      deleteButton,
    ]);
  }

  // (b) pinAction + getMenuItems + retainArchiveAction: true (non-null trailingAction containing MoreActionsButton)
  //     in EN and Japanese -> must pick thread-primary-action, never Pin or MoreActions.
  for (const scenario of [
    { pinLabel: "Pin chat", archiveLabel: "Archive chat", moreLabel: "More actions" },
    { pinLabel: "チャットを固定", archiveLabel: "チャットをアーカイブ", moreLabel: "その他の操作" },
  ]) {
    let moreButton;
    const runtime = loadDirectInjection({
      withPinButton: true,
      beforeRun({ actionBar, archiveButton, pinButton, thread }) {
        pinButton.setAttribute("aria-label", scenario.pinLabel);
        archiveButton.setAttribute("aria-label", scenario.archiveLabel);
        moreButton = new FakeElement("button", {
          "aria-haspopup": "menu",
          "aria-label": scenario.moreLabel,
        });
        actionBar.appendChild(moreButton);
        const evFiber = {
          memoizedProps: {
            archive: () => {},
            archiveAriaLabel: scenario.archiveLabel,
            getMenuItems: () => [],
            pinAction: { ariaLabel: scenario.pinLabel, isPinned: false, save: async () => {} },
            primaryAction: undefined,
            retainArchiveAction: true,
          },
          return: { memoizedProps: {}, return: null, stateNode: thread },
        };
        const mqFiber = {
          memoizedProps: {
            actions: [
              { id: "thread-pin-action", ariaLabel: scenario.pinLabel, onClick: () => {} },
              { id: "thread-primary-action", ariaLabel: scenario.archiveLabel, onClick: () => {} },
            ],
            leadingAction: null,
            trailingAction: { type: "Fragment", props: { children: [{}, null] } },
          },
          return: evFiber,
        };
        attachEvButtonFiber(pinButton, { key: "thread-pin-action", mqFiber });
        attachEvButtonFiber(archiveButton, { key: "thread-primary-action", tooltipWraps: 3, mqFiber });
        attachEvButtonFiber(moreButton, {
          mqFiber,
          ekProps: { ariaLabel: scenario.moreLabel, getItems: () => [], onBeforeOpen: () => {} },
        });
      },
    });
    const exportButton = runtime.thread.querySelector("[data-codey-session-export]");
    const providerButton = runtime.thread.querySelector("[data-codey-session-provider]");
    const deleteButton = runtime.thread.querySelector("[data-codey-session-delete]");
    assert.ok(exportButton, `expected export button in eV combo (b) (${scenario.archiveLabel})`);
    assert.ok(deleteButton, `expected delete button in eV combo (b) (${scenario.archiveLabel})`);
    assert.deepEqual(runtime.actionBar.children, [
      runtime.pinButton,
      exportButton,
      providerButton,
      runtime.archiveButton,
      deleteButton,
      moreButton,
    ]);
  }

  // (c) pinAction + getMenuItems + retainArchiveAction: false (`actions: [thread-pin-action]`,
  //     archiveAriaLabel still set on eV, trailingAction = MoreActionsButton) -> must return undefined
  //     and NEVER mount export/delete beside Pin or MoreActions (even without aria-haspopup on MoreActions).
  for (const withAriaHasPopup of [true, false]) {
    const runtime = loadDirectInjection({
      withPinButton: true,
      beforeRun({ actionBar, archiveButton, pinButton, thread }) {
        archiveButton.remove();
        pinButton.setAttribute("aria-label", "チャットを固定");
        const moreButton = new FakeElement("button", {
          "aria-label": "その他の操作",
          ...(withAriaHasPopup ? { "aria-haspopup": "menu" } : {}),
        });
        actionBar.appendChild(moreButton);
        const evFiber = {
          memoizedProps: {
            archive: () => {},
            archiveAriaLabel: "Archive chat",
            getMenuItems: () => [],
            pinAction: { ariaLabel: "チャットを固定", isPinned: false, save: async () => {} },
            primaryAction: undefined,
            retainArchiveAction: false,
          },
          return: { memoizedProps: {}, return: null, stateNode: thread },
        };
        const mqFiber = {
          memoizedProps: {
            actions: [
              { id: "thread-pin-action", ariaLabel: "チャットを固定", onClick: () => {} },
            ],
            leadingAction: null,
            trailingAction: { type: "ek" },
          },
          return: evFiber,
        };
        attachEvButtonFiber(pinButton, { key: "thread-pin-action", mqFiber });
        attachEvButtonFiber(moreButton, { mqFiber });
      },
    });
    assert.equal(runtime.thread.querySelector("[data-codey-session-export]"), null);
    assert.equal(runtime.thread.querySelector("[data-codey-session-provider]"), null);
    assert.equal(runtime.thread.querySelector("[data-codey-session-delete]"), null);
  }
});

test("installTasksImportButton works in zh-TW/zh-HK, zh-CN, and arbitrary locales via aria-haspopup='menu' and React Fiber IDs", () => {
  // 1. zh-TW/zh-HK and zh-CN localized labels & headings.
  for (const scenario of [
    { heading: "Tasks", localizedHeading: "對話", optionsLabel: "對話側邊欄選項", newLabel: "新對話" },
    { heading: "Recents", localizedHeading: "聊天", optionsLabel: "聊天侧边栏选项", newLabel: "新聊天" },
    { heading: "Chats", localizedHeading: "Chats", optionsLabel: "Chat sidebar options", newLabel: "New chat" },
  ]) {
    const runtime = loadDirectInjection({
      beforeRun({ newTaskButton, tasksOptionsButton, tasksSection, tasksToggle }) {
        tasksSection.setAttribute("data-app-action-sidebar-section-heading", scenario.heading);
        tasksToggle.textContent = scenario.localizedHeading;
        tasksOptionsButton.setAttribute("aria-label", scenario.optionsLabel);
        tasksOptionsButton.setAttribute("class", "native-options-only");
        newTaskButton.setAttribute("aria-label", scenario.newLabel);
        newTaskButton.setAttribute("class", "native-new-chat-pill");
      },
    });
    const importButton = runtime.tasksSection.querySelector("[data-codey-tasks-import]");
    assert.ok(importButton, `expected tasks import button for ${scenario.optionsLabel}`);
    assert.equal(importButton.getAttribute("class"), "native-new-chat-pill");
    assert.deepEqual(runtime.tasksActionBar.children, [
      importButton,
      runtime.tasksOptionsButton,
      runtime.newTaskButton,
    ]);
  }

  // 2. Arbitrary locale (Japanese) via aria-haspopup="menu" + sibling non-menu action button.
  const menuAttrRuntime = loadDirectInjection({
    beforeRun({ newTaskButton, tasksOptionsButton, tasksSection, tasksToggle }) {
      tasksSection.setAttribute("data-app-action-sidebar-section-heading", "Tasks");
      tasksToggle.textContent = "チャット";
      tasksOptionsButton.setAttribute("aria-label", "チャットサイドバーオプション");
      tasksOptionsButton.setAttribute("aria-haspopup", "menu");
      tasksOptionsButton.setAttribute("class", "native-options-only");
      newTaskButton.setAttribute("aria-label", "新しいチャット");
      newTaskButton.setAttribute("class", "native-ja-new-chat-pill");
    },
  });
  const jaImportButton = menuAttrRuntime.tasksSection.querySelector("[data-codey-tasks-import]");
  assert.ok(jaImportButton);
  assert.equal(jaImportButton.getAttribute("class"), "native-ja-new-chat-pill");
  assert.deepEqual(menuAttrRuntime.tasksActionBar.children, [
    jaImportButton,
    menuAttrRuntime.tasksOptionsButton,
    menuAttrRuntime.newTaskButton,
  ]);

  // 3. Arbitrary locale (German) via React Fiber IDs without aria-haspopup="menu".
  const fiberTasksRuntime = loadDirectInjection({
    beforeRun({ newTaskButton, tasksOptionsButton, tasksSection, tasksToggle }) {
      tasksSection.setAttribute("data-app-action-sidebar-section-heading", "Recents");
      tasksToggle.textContent = "Chats";
      tasksOptionsButton.setAttribute("aria-label", "Chat-Seitenleistenoptionen");
      tasksOptionsButton.setAttribute("class", "native-options-only");
      tasksOptionsButton.__reactFiber$test = {
        memoizedProps: {},
        return: {
          memoizedProps: { id: "sidebarElectron.flatProjectSidebar.chatOptionsLabel" },
          return: null,
        },
      };
      newTaskButton.setAttribute("aria-label", "Neuer Chat");
      newTaskButton.setAttribute("class", "native-de-new-chat-pill");
      newTaskButton.__reactFiber$test = {
        memoizedProps: {
          children: { props: { id: "sidebarElectron.newThread" } },
        },
        return: null,
      };
    },
  });
  const deImportButton = fiberTasksRuntime.tasksSection.querySelector("[data-codey-tasks-import]");
  assert.ok(deImportButton);
  assert.equal(deImportButton.getAttribute("class"), "native-de-new-chat-pill");
  assert.deepEqual(fiberTasksRuntime.tasksActionBar.children, [
    deImportButton,
    fiberTasksRuntime.tasksOptionsButton,
    fiberTasksRuntime.newTaskButton,
  ]);
});

test("dictation Enter shortcut preserves zh-HK/zh-TW/zh-CN Stop button and works in arbitrary locales via [data-dictation-recording-controls] and React Fiber IDs", () => {
  // 1. zh-HK ("停止口述" + "結束聽寫並提交") and zh-TW ("停止聽寫" + "轉錄並傳送").
  for (const [stopLabel, submitLabel] of [
    ["停止口述", "結束聽寫並提交"],
    ["停止聽寫", "轉錄並傳送"],
    ["停止听写", "转录并发送"],
  ]) {
    const runtime = loadDirectInjection();
    const bar = runtime.document.body.appendChild(new FakeElement("div", {
      "data-dictation-recording-controls": "",
    }));
    const cancelButton = bar.appendChild(new FakeElement("button", { "aria-label": "取消聽寫" }));
    const stopButton = bar.appendChild(new FakeElement("button", { "aria-label": stopLabel }));
    const submitButton = bar.appendChild(new FakeElement("button", { "aria-label": submitLabel }));
    let submitClicks = 0;
    submitButton.addEventListener("click", () => { submitClicks += 1; });

    // Enter on Stop dictation button must keep native stop-and-insert behavior.
    runtime.document.activeElement = stopButton;
    const stopEnter = runtime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: stopButton });
    assert.equal(stopEnter.defaultPrevented, false, `Enter on "${stopLabel}" should not be hijacked`);
    assert.equal(submitClicks, 0);

    // Enter on Cancel button triggers Transcribe and send.
    runtime.document.activeElement = cancelButton;
    const cancelEnter = runtime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: cancelButton });
    assert.equal(cancelEnter.defaultPrevented, true);
    assert.equal(submitClicks, 1);
  }

  // 2. Arbitrary locale (German) via React Fiber IDs (`composer.dictation.submit.aria` / `composer.dictation.cancel.aria`).
  const deRuntime = loadDirectInjection();
  const deBar = deRuntime.document.body.appendChild(new FakeElement("div", {
    "data-dictation-recording-controls": "",
  }));
  const deCancel = deBar.appendChild(new FakeElement("button", { "aria-label": "Diktat abbrechen" }));
  const deStop = deBar.appendChild(new FakeElement("button", { "aria-label": "Diktat beenden" }));
  deStop.__reactFiber$test = {
    memoizedProps: {},
    return: { memoizedProps: { content: { props: { id: "composer.dictation.cancel.aria" } } }, return: null },
  };
  const deSubmit = deBar.appendChild(new FakeElement("button", { "aria-label": "Transkribieren und senden" }));
  deSubmit.__reactFiber$test = {
    memoizedProps: {},
    return: { memoizedProps: { content: { props: { id: "composer.dictation.submit.aria" } } }, return: null },
  };
  let deSubmitClicks = 0;
  deSubmit.addEventListener("click", () => { deSubmitClicks += 1; });

  deRuntime.document.activeElement = deStop;
  const deStopEnter = deRuntime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: deStop });
  assert.equal(deStopEnter.defaultPrevented, false);
  assert.equal(deSubmitClicks, 0);

  deRuntime.document.activeElement = deCancel;
  const deCancelEnter = deRuntime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: deCancel });
  assert.equal(deCancelEnter.defaultPrevented, true);
  assert.equal(deSubmitClicks, 1);

  // 3. Arbitrary locale (Japanese) scoped by [data-dictation-recording-controls] + [data-dictation-button="dictating"] without Fiber.
  const jaRuntime = loadDirectInjection();
  const jaBar = jaRuntime.document.body.appendChild(new FakeElement("div", {
    "data-dictation-recording-controls": "",
  }));
  const jaCancel = jaBar.appendChild(new FakeElement("button", { "aria-label": "音声入力をキャンセル" }));
  const jaWaveform = jaBar.appendChild(new FakeElement("button", {
    "aria-label": "ライブ文字起こしを表示",
    "aria-pressed": "false",
  }));
  jaWaveform.appendChild(new FakeElement("canvas"));
  const jaStop = jaBar.appendChild(new FakeElement("button", {
    "aria-label": "音声入力を停止",
    "data-dictation-button": "dictating",
  }));
  const jaSubmit = jaBar.appendChild(new FakeElement("button", { "aria-label": "文字起こしして送信" }));
  let jaSubmitClicks = 0;
  jaSubmit.addEventListener("click", () => { jaSubmitClicks += 1; });

  jaRuntime.document.activeElement = jaStop;
  const jaStopEnter = jaRuntime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: jaStop });
  assert.equal(jaStopEnter.defaultPrevented, false);
  assert.equal(jaSubmitClicks, 0);

  jaRuntime.document.activeElement = jaCancel;
  const jaCancelEnter = jaRuntime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: jaCancel });
  assert.equal(jaCancelEnter.defaultPrevented, true);
  assert.equal(jaSubmitClicks, 1);

  // 4. [data-dictation-recording-controls] without a submit button after Stop must NOT hijack Enter.
  jaSubmit.remove();
  const noSubmitEnter = jaRuntime.dispatchWindowEvent("keydown", { key: "Enter", keyCode: 13, target: jaCancel });
  assert.equal(noSubmitEnter.defaultPrevented, false);
  assert.equal(jaSubmitClicks, 1);
});
