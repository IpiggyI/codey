import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";
import { FakeElementCore } from "./helpers/fake-element.mjs";

const source = readFileSync(new URL("../public/codey-inject.js", import.meta.url), "utf8");
const flush = () => new Promise((resolve) => setImmediate(resolve));
const idAttribute = "data-app-action-sidebar-thread-id";
const provider = "[data-codey-session-provider]";
const text = (node) => [node.textContent, ...node.children.map(text)].join(" ");

class Element extends FakeElementCore {
  showModal() { this.open = true; }
  close() { this.open = false; }
  fire(type, extra = {}) {
    const stopped = [];
    this.dispatchEvent({
      type, ...extra,
      preventDefault() { stopped.push("default"); },
      stopPropagation() { stopped.push("propagation"); },
      stopImmediatePropagation() { stopped.push("immediate"); },
    });
    return stopped;
  }
}

function setup({ inspect = {}, migrate, result = () => ({ status: "ok", result: null }) } = {}) {
  const calls = [];
  const toasts = [];
  const document = new Element("document");
  document.documentElement = document.appendChild(new Element("html"));
  document.body = document.documentElement.appendChild(new Element("body"));
  document.getElementById = (id) => document.querySelector("#" + id);
  document.createElement = (tag) => new Element(tag);
  const thread = document.body.appendChild(new Element("div", { attributes: {
    [idAttribute]: "local:one", "data-app-action-sidebar-thread-title": "<原会话>",
  } }));
  const rail = thread.appendChild(new Element());
  rail.appendChild(new Element("button", { attributes: { "aria-label": "归档任务", class: "native" } }));
  const window = Object.assign(new Element(), {
    clearTimeout() {},
    setTimeout(fn, delay) { if (delay === 400) fn(); },
    getComputedStyle: () => ({ display: "flex" }),
    __codeyShowRuntimeToast: (...args) => toasts.push(args),
    __codexSessionDeleteBridge(path, payload) {
      calls.push([path, { ...payload }]);
      if (path === "/session/provider/result") return result();
      if (path === "/session/provider/inspect") return {
        status: "ok", sessionId: payload.sessionId, sourceProvider: "old", sourceConfigured: false,
        model: "model-a", supported: true, targets: [{ providerId: "new", label: "<新服务>" }], ...inspect,
      };
      if (path === "/session/provider/migrate") return migrate?.() || { status: "migrating" };
      return Promise.resolve({ status: "ok" });
    },
  });
  const context = {
    window, document, HTMLElement: Element, MutationObserver: class { observe() {} },
    location: { pathname: "/c/one", search: "" }, URLSearchParams, URL, console,
  };
  const install = () => vm.runInNewContext(source, context);
  install();
  window.__codeyInstallSessionActions();
  const button = thread.querySelector(provider);
  const open = async () => {
    assert.deepEqual(button.fire("click"), ["default", "propagation", "immediate"]);
    await flush();
    const dialog = document.querySelector("dialog");
    assert.ok(dialog.open);
    const select = dialog.querySelector("select");
    const [cancel, confirm] = dialog.querySelectorAll("button");
    const choose = () => {
      select.value = "new";
      select.fire("change");
    };
    return { dialog, select, cancel, confirm, choose };
  };
  return { install, window, document, thread, button, calls, toasts, open };
}

test("迁移按钮拦截行事件，弹窗显示会话信息和风险，明确选择后才允许提交一次", async () => {
  let release;
  const pending = new Promise((resolve) => { release = resolve; });
  const { button, document, calls, open } = setup({ migrate: () => pending });
  assert.equal(button.getAttribute("class"), "native");
  assert.equal(button.getAttribute("aria-label"), "迁移模型供应商");
  button.fire("mouseenter");
  assert.match(text(document.querySelector('[role="tooltip"]')), /迁移模型供应商/);
  for (const type of ["pointerdown", "mousedown", "mouseup", "touchstart"]) {
    assert.deepEqual(button.fire(type), ["default", "propagation", "immediate"]);
  }
  const { dialog, select, confirm, choose } = await open();
  for (const part of ["<原会话>", "old", "配置中已不存在", "model-a", "全部历史发给目标服务",
    "关闭并重新打开", "所有正在执行的任务都会中断", "只迁移这个会话", "不切换当前渠道",
    "不支持当前模型", "加密推理内容", "换模型", "原供应商仍可用时迁移回去", "先打开一次这个会话"]) {
    assert.ok(text(dialog).includes(part), part);
  }
  assert.deepEqual(select.children.map((option) => [option.value, option.textContent]),
    [["", "请选择目标供应商"], ["new", "<新服务>"]]);
  assert.equal(select.value, "");
  assert.ok(confirm.disabled);
  confirm.click();
  assert.deepEqual(calls, [["/session/provider/result", {}], ["/session/provider/inspect", { sessionId: "one" }]]);
  choose();
  assert.equal(confirm.disabled, false);
  confirm.click();
  assert.ok(confirm.disabled && select.disabled);
  confirm.click();
  assert.deepEqual(calls.slice(2), [["/session/provider/migrate", {
    sessionId: "one", expectedSourceProvider: "old", targetProvider: "new",
  }]]);
  release({ status: "migrating" });
  await flush();
  assert.match(text(dialog), /正在迁移.*Codex 会重新打开/);
  assert.ok(confirm.disabled);
});

async function startMigration(readResult) {
  let reads = 0;
  const runtime = setup({ result() {
    if (reads++ === 0) return { status: "ok", result: null };
    return readResult(reads - 1);
  } });
  const ui = await runtime.open();
  let now = 0;
  const timers = new Map();
  runtime.window.setTimeout = (fn, delay) => {
    timers.set(fn, now + delay);
    return fn;
  };
  runtime.window.clearTimeout = (fn) => timers.delete(fn);
  const advance = async (ms) => {
    const end = now + ms;
    while (timers.size) {
      const [fn, at] = [...timers].sort((a, b) => a[1] - b[1])[0];
      if (at > end) break;
      now = at;
      timers.delete(fn);
      fn();
      await flush();
    }
    now = end;
  };
  ui.choose();
  ui.confirm.click();
  await flush();
  assert.ok(ui.confirm.disabled);
  return { ...runtime, ...ui, timers, advance, polls: () => reads - 1 };
}

test("停止 Codex 失败时只提示一次，保留目标并允许重新提交", async () => {
  const ui = await startMigration((attempt) => {
    if (attempt === 1) throw new Error("暂时不可用");
    return { status: "ok", result: attempt === 2 ? null : { status: "refused", message: "无法停止 Codex" } };
  });
  await ui.advance(2000);
  assert.ok(ui.confirm.disabled);
  await ui.advance(60_000);
  assert.equal(ui.polls(), 3);
  assert.deepEqual(ui.toasts, [["无法停止 Codex", "error"]]);
  assert.match(text(ui.dialog), /无法停止 Codex/);
  assert.equal(ui.timers.size, 0);
  assert.equal(ui.select.disabled, false);
  assert.equal(ui.select.value, "new");
  assert.equal(ui.confirm.disabled, false);
  ui.confirm.click();
  assert.equal(ui.calls.filter(([path]) => path === "/session/provider/migrate").length, 2);
});

test("关闭弹窗后仍读取迁移结果并释放提交锁", async () => {
  const ui = await startMigration(() => ({ result: { status: "migrated", message: "迁移完成" } }));
  ui.cancel.click();
  await ui.advance(60_000);
  assert.deepEqual(ui.toasts, [["迁移完成", "success"]]);
  assert.equal(ui.polls(), 1);
  await ui.open();
});

test("结果一直为空或查询无响应时限时解锁，迟到的响应不影响下一次提交", async () => {
  for (const stalled of [false, true]) {
    let release;
    const pending = new Promise((resolve) => { release = resolve; });
    const ui = await startMigration(() => stalled ? pending : { result: null });
    await ui.advance(30_000);
    assert.ok(ui.polls() > 0 && ui.polls() <= 30);
    if (stalled) assert.equal(ui.polls(), 1);
    assert.equal(ui.timers.size, 0);
    assert.equal(ui.confirm.disabled, false);
    assert.equal(ui.select.disabled, false);
    ui.confirm.click();
    await flush();
    release({ result: { status: "refused", message: "迟到的结果" } });
    await flush();
    assert.ok(ui.confirm.disabled);
    assert.equal(ui.toasts.some(([message]) => message === "迟到的结果"), false);
  }
});

test("卸载清理轮询及超时计时器，忽略在途结果", async () => {
  for (const elapsed of [0, 1000]) {
    let release;
    const pending = new Promise((resolve) => { release = resolve; });
    const ui = await startMigration(() => pending);
    await ui.advance(elapsed);
    assert.ok(ui.timers.size > 0);
    ui.window.__codeySessionToolsInstall.dispose();
    assert.equal(ui.timers.size, 0);
    release({ result: { status: "refused", message: "无法停止" } });
    await flush();
    await ui.advance(60_000);
    assert.equal(ui.polls(), elapsed ? 1 : 0);
    assert.deepEqual(ui.toasts, []);
  }
});

test("不支持、目标为空或读取失败时说明原因并拒绝提交", async () => {
  for (const [inspect, message] of [
    [{ supported: false, reason: "会话格式不支持" }, /会话格式不支持/],
    [{ targets: [], model: null }, /没有可用的目标供应商/],
    [{ status: "failed", message: "无法解析配置" }, /无法解析配置/],
  ]) {
    const { open, calls } = setup({ inspect });
    const { dialog, select, confirm, choose } = await open();
    assert.match(text(dialog), message);
    choose();
    assert.ok(select.disabled && confirm.disabled);
    confirm.click();
    assert.equal(calls.length, 2);
  }
});

test("复用行点击时读取最新身份，确认前再次复用、移除或变为远端时拒绝迁移", async () => {
  for (const change of [
    (row) => row.setAttribute(idAttribute, "local:three"),
    (row) => row.remove(),
    (row) => row.setAttribute("data-app-action-sidebar-thread-host-id", "host"),
  ]) {
    const { thread, calls, open } = setup();
    thread.setAttribute(idAttribute, "local:two");
    const { choose, confirm, dialog } = await open();
    assert.deepEqual(calls[1], ["/session/provider/inspect", { sessionId: "two" }]);
    choose();
    change(thread);
    confirm.click();
    assert.match(text(dialog), /会话已删除或列表已更新/);
    assert.equal(calls.length, 2);
  }
});

for (const source of ["归档属性", "React 属性"]) {
  test(`侧栏保留临时 ID 时使用${source}中的正式会话 ID 查询并提交迁移`, async () => {
    const { thread, calls, open } = setup();
    const sessionId = "019f8339-ddc1-7652-8922-13e2b52d0d00";
    thread.setAttribute(idAttribute, "local:client-new-thread:temporary-id");
    if (source === "归档属性") {
      thread.setAttribute("data-sidebar-archive-thread-id", sessionId);
    } else {
      thread.__reactFiber$test = { memoizedProps: { entry: { conversationId: sessionId } } };
    }
    const { choose, confirm } = await open();
    choose();
    confirm.click();
    await flush();
    assert.deepEqual(calls, [
      ["/session/provider/result", {}],
      ["/session/provider/inspect", { sessionId }],
      ["/session/provider/migrate", { sessionId, expectedSourceProvider: "old", targetProvider: "new" }],
    ]);
  });
}

test("草稿和远端主机会话不查询迁移信息", () => {
  const { thread, calls, button, toasts } = setup();
  for (const id of ["client-new-thread:draft", "local:client-new-thread:draft", "remote:one", "local:remote:one", "local:one"]) {
    thread.setAttribute(idAttribute, id);
    if (id === "local:one") thread.setAttribute("data-app-action-sidebar-thread-host-id", "host");
    button.fire("click");
    assert.match(toasts.at(-1)[0], /不支持/);
  }
  assert.equal(calls.length, 1);
});

test("运行中先停止任务，迁移失败或重启中可重试", async () => {
  const responses = [{ status: "failed", message: "供应商已变更" }, { status: "already_restarting" }];
  const { document, calls, open } = setup({ migrate: () => responses.shift() });
  const { dialog, choose, confirm } = await open();
  choose();
  const stop = document.body.appendChild(new Element("button", { attributes: { "aria-label": "停止生成" } }));
  confirm.click();
  assert.match(text(dialog), /先停止任务/);
  assert.equal(calls.length, 2);
  stop.remove();
  for (const pattern of [/供应商已变更/, /稍后再试/]) {
    confirm.click();
    await flush();
    assert.match(text(dialog), pattern);
    assert.equal(confirm.disabled, false);
  }
  assert.equal(calls.length, 4);
});

test("取消、原生退出、点击外部和卸载均清理弹窗，旧按钮不能提交", async () => {
  const { open, window, thread, calls } = setup();
  for (const close of [
    ({ cancel }) => cancel.click(),
    ({ dialog }) => dialog.fire("cancel"),
    ({ dialog }) => dialog.fire("click", { clientX: -1, clientY: -1 }),
    () => window.__codeySessionToolsInstall.dispose(),
  ]) {
    const ui = await open();
    ui.choose();
    close(ui);
    assert.equal(ui.dialog.isConnected, false);
    ui.confirm.click();
  }
  assert.equal(thread.querySelector(provider), null);
  assert.equal(calls.length, 5);
});

test("安装只读取一次迁移结果，按状态提示，空结果和桥接异常不影响侧栏", async () => {
  for (const status of ["migrated", "failed", "refused", null, "throw", "reject"]) {
    const { install, calls, button, toasts } = setup({ result() {
      if (status === "throw") throw new Error("不可用");
      if (status === "reject") return Promise.reject(new Error("不可用"));
      return { status: "ok", result: status && { status, message: "结果" } };
    } });
    install();
    await flush();
    assert.ok(button);
    assert.deepEqual(calls, [["/session/provider/result", {}]]);
    assert.deepEqual(toasts, status === "migrated" ? [["结果", "success"]]
      : ["failed", "refused"].includes(status) ? [["结果", "error"]] : []);
  }
});
