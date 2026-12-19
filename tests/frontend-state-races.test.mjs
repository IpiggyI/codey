import assert from "node:assert/strict";
import test from "node:test";

import { autoStubModule, collectElements, createModuleGraph, elementProps, elementType, textContent } from "./helpers/jsx-tree.mjs";

const { configApplyFailureToast } = createModuleGraph(new URL("../src/configApply.ts", import.meta.url)).exports;
const flush = () => new Promise(resolve => setImmediate(resolve));
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};

// 保留 hook 状态和 effect 清理，并用可控计时器驱动真实的运行状态轮询。
function runtimeStatusHarness(context) {
  let cursor = 0, now = 0, timerId = 0, current;
  const hooks = [], effects = [], timers = new Map(), requests = [];
  const same = (a, b) => a && b && a.length === b.length && a.every((value, index) => Object.is(value, b[index]));
  const react = {
    useState(initial) {
      const index = cursor++;
      const cell = hooks[index] ??= { value: typeof initial === "function" ? initial() : initial };
      cell.set ??= next => { cell.value = typeof next === "function" ? next(cell.value) : next; };
      return [cell.value, cell.set];
    },
    useRef(initial) { return hooks[cursor++] ??= { current: initial }; },
    useMemo(factory, deps) {
      const index = cursor++, previous = hooks[index];
      if (!previous || !same(previous.deps, deps)) hooks[index] = { deps, value: factory() };
      return hooks[index].value;
    },
    useCallback(callback, deps) { return react.useMemo(() => callback, deps); },
    useEffect(effect, deps) {
      const index = cursor++, previous = hooks[index];
      if (previous && same(previous.deps, deps)) return;
      hooks[index] = { deps, cleanup: previous?.cleanup };
      effects.push(() => { hooks[index].cleanup?.(); hooks[index].cleanup = effect(); });
    },
  };
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, "window");
  Object.defineProperty(globalThis, "window", { configurable: true, value: {
    setTimeout: (fn, delay) => { timers.set(++timerId, { fn, at: now + delay }); return timerId; },
    clearTimeout: id => timers.delete(id),
    addEventListener() {}, removeEventListener() {},
  } });
  const realNow = Date.now;
  Date.now = () => now;
  const graph = createModuleGraph(new URL("../src/useRuntimeStatus.ts", import.meta.url), { stubs: {
    react,
    "./api": { invoke: (command, args) => { const call = { command, args, ...deferred() }; requests.push(call); return call.promise; } },
    "./appUtils": { withTimeout: promise => promise },
  } });
  const render = () => {
    cursor = 0;
    current = graph.exports.useRuntimeStatus({ active: true, embedded: false });
    effects.splice(0).forEach(effect => effect());
    return current;
  };
  const tick = async () => {
    const entry = [...timers].sort((a, b) => a[1].at - b[1].at)[0];
    if (!entry) return false;
    timers.delete(entry[0]); now = entry[1].at; entry[1].fn();
    await flush();
    return true;
  };
  context.after(() => {
    hooks.forEach(hook => hook?.cleanup?.());
    Date.now = realNow;
    if (previousWindow) Object.defineProperty(globalThis, "window", previousWindow);
    else delete globalThis.window;
  });
  render();
  return { render, tick, timers, requests, get current() { return current; } };
}

test("an older runtime status response cannot replace a newer accepted application", async context => {
  const h = runtimeStatusHarness(context);
  const late = h.current.refreshStatus();
  h.current.acceptConfigApply({ revision: 2, state: "pending" });
  h.render();
  h.requests[0].resolve({ running: true, configApply: { revision: 1, state: "failed", error: "旧错误" }, restartRequired: true });
  await late; await flush(); h.render();
  assert.deepEqual(h.current.status.configApply, { revision: 2, state: "pending" });
  assert.notEqual(h.current.status.restartRequired, true);
});

test("a late pending reply cannot reopen an application that already completed", async context => {
  const h = runtimeStatusHarness(context);
  h.current.acceptConfigApply({ revision: 3, state: "applied" });
  assert.deepEqual(h.current.acceptConfigApply({ revision: 3, state: "pending" }), { revision: 3, state: "applied" });
  h.render();
  assert.equal(h.current.status.configApply.state, "applied");
  assert.equal(h.timers.size, 0, "a completed application does not poll");
});

test("a pending runtime response waits for the final restart judgement", async context => {
  const h = runtimeStatusHarness(context);
  let refresh = h.current.refreshStatus();
  h.requests.at(-1).resolve({ running: true, restartRequired: false });
  await refresh; await flush(); h.render();
  refresh = h.current.refreshStatus();
  h.requests.at(-1).resolve({ running: true, restartRequired: true, configApply: { revision: 2, state: "pending" } });
  await refresh; await flush(); h.render();
  assert.equal(h.current.status.restartRequired, false);
  refresh = h.current.refreshStatus();
  h.requests.at(-1).resolve({ running: true, restartRequired: true, configApply: { revision: 2, state: "restart_required" } });
  await refresh; await flush(); h.render();
  assert.equal(h.current.status.restartRequired, true);
});

test("two saves in a row poll until the later save finishes and then stop", async context => {
  const h = runtimeStatusHarness(context);
  h.current.acceptConfigApply({ revision: 1, state: "pending" });
  h.current.acceptConfigApply({ revision: 2, state: "pending" });
  h.render();
  assert.equal(configApplyFailureToast(h.current.status.configApply, h.current.configApplyError), null);
  const replies = [
    { revision: 1, state: "applied" },
    { revision: 2, state: "pending" },
    { revision: 2, state: "applied" },
  ];
  while (await h.tick()) {
    const request = h.requests.at(-1);
    assert.equal(request.command, "runtime_status");
    assert.deepEqual(request.args, { refreshInjectionStatus: false });
    request.resolve({ running: true, configApply: replies.shift() });
    await flush(); h.render();
  }
  assert.deepEqual(replies, []);
  assert.deepEqual(h.current.status.configApply, { revision: 2, state: "applied" });
  assert.equal(configApplyFailureToast(h.current.status.configApply, h.current.configApplyError), null);
  assert.equal(h.timers.size, 0);
});

test("a failed application reports its reason through the failure toast and stops polling", async context => {
  const h = runtimeStatusHarness(context);
  h.current.acceptConfigApply({ revision: 4, state: "pending" });
  h.render();
  assert.equal(await h.tick(), true);
  h.requests.at(-1).resolve({ running: true, configApply: { revision: 4, state: "failed", error: "连接中断" } });
  await flush(); h.render();
  assert.equal(h.current.status.configApply.error, "连接中断");
  assert.equal(configApplyFailureToast(h.current.status.configApply, h.current.configApplyError)?.text, "连接中断");
  assert.equal(h.timers.size, 0);
});

// 在真实挂载与清理语义下运行官方账号面板：额度结果由测试改写后重新渲染，订阅查询走可控的 deferred。
function accountPanelHarness(context, { ids = ["one"], plan = "plus" } = {}) {
  let cursor = 0;
  const hooks = [], effects = [], calls = [], refreshed = [];
  const same = (a, b) => a && b && a.length === b.length && a.every((value, index) => Object.is(value, b[index]));
  const react = {
    memo: component => component,
    useState(initial) {
      const index = cursor++;
      const cell = hooks[index] ??= { value: typeof initial === "function" ? initial() : initial };
      cell.set ??= next => { cell.value = typeof next === "function" ? next(cell.value) : next; };
      return [cell.value, cell.set];
    },
    useRef(initial) { return hooks[cursor++] ??= { current: initial }; },
    useEffect(effect, deps) {
      const index = cursor++, previous = hooks[index];
      if (previous && same(previous.deps, deps)) return;
      hooks[index] = { deps, cleanup: previous?.cleanup };
      effects.push(() => { hooks[index].cleanup?.(); hooks[index].cleanup = effect(); });
    },
  };
  const account = id => ({ id, accountId: `acct-${id}`, addedAt: 1, invalid: false, isDefault: false, email: `${id}@example.invalid` });
  const hook = {
    view: { accounts: ids.map(account), defaultAccountId: null, officialAccountAvailable: true, officialAccountStatus: "authenticated", switchDisabledReason: null },
    loadError: "", accountSwitched: false, usages: {}, usageLoading: {},
    apply() {}, refresh: async () => {}, refreshUsage: async id => { refreshed.push(id); },
  };
  const props = { active: true, disabled: false, refreshKey: 0, popupContainer: null, onSwitch: async () => null, onAccountsChanged() {}, onNotice() {}, onRequestConfirmation() {} };
  const ui = autoStubModule("ui");
  const graph = createModuleGraph(new URL("../src/OfficialAccountsPanel.tsx", import.meta.url), { stubs: {
    react,
    "./components/ui": ui,
    "@tabler/icons-react": autoStubModule("icons"),
    "./api": { invoke: (command, args) => { const call = { command, args, ...deferred() }; calls.push(call); return call.promise; } },
    "./useOfficialAccounts": { useOfficialAccounts: () => hook },
    "./useOfficialAccountLoginPoll": { useOfficialAccountLoginPoll() {} },
    "./features/codex-extensions/download": { downloadResource() {} },
  } });
  let tree;
  const pass = () => {
    cursor = 0;
    tree = graph.exports.OfficialAccountsPanel(props);
    effects.splice(0).forEach(effect => effect());
  };
  // 第二遍渲染读取 effect 同步写入的状态，等同 React 在 effect 之后的重渲染。
  const render = () => { pass(); pass(); return tree; };
  context.after(() => hooks.forEach(cell => cell?.cleanup?.()));
  const usage = (planType = plan) => ({ status: "ok", snapshot: { fetchedAt: 1, planType, primary: { usedPercent: 12, windowMinutes: 300 } } });
  const card = id => collectElements(tree, node => node.type === "li" && textContent(node).includes(`${id}@`))[0];
  const refreshButton = id => collectElements(card(id), node => elementType(node) === ui.Button && node.props["aria-label"] === "刷新账号额度")[0];
  const subscriptionCalls = () => calls.filter(call => call.command === "query_official_account_subscription");
  const settle = async () => { await flush(); render(); };
  render();
  return { hook, props, calls, refreshed, render, settle, usage, card, refreshButton, subscriptionCalls, account };
}

const expiry2099 = new Date(2099, 0, 3, 5, 7).getTime() / 1000;

test("账号额度查询成功后查询套餐到期时间并按本地时间显示；没有到期时间或已过期时不显示", async context => {
  const h = accountPanelHarness(context, { ids: ["one", "two"] });
  h.hook.usages = { one: h.usage(), two: h.usage("pro") };
  h.render();
  assert.deepEqual(h.subscriptionCalls().map(call => call.args), [{ accountId: "one" }, { accountId: "two" }]);
  assert.match(textContent(h.card("one")), /正在查询到期时间/);
  h.subscriptionCalls()[0].resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  h.subscriptionCalls()[1].resolve({ status: "ok", subscriptionExpiresAt: null });
  await h.settle();
  assert.match(textContent(h.card("one")), /套餐到期 2099-01-03 05:07/);
  assert.doesNotMatch(textContent(h.card("two")), /套餐到期|到期时间|正在查询/);

  h.hook.usages = { ...h.hook.usages, two: h.usage("pro") };
  h.render();
  h.subscriptionCalls().at(-1).resolve({ status: "ok", subscriptionExpiresAt: 1_000_000_000 });
  await h.settle();
  assert.doesNotMatch(textContent(h.card("two")), /套餐到期/, "已过期的时间戳不显示");
});

test("订阅查询失败只提示到期时间，不影响额度、失效状态和其他账号", async context => {
  const h = accountPanelHarness(context, { ids: ["one", "two"] });
  h.hook.usages = { one: h.usage(), two: h.usage() };
  h.render();
  h.subscriptionCalls()[0].reject(new Error("官方订阅接口返回 403"));
  h.subscriptionCalls()[1].resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  await h.settle();
  assert.match(textContent(h.card("one")), /到期时间查询失败/);
  assert.doesNotMatch(textContent(h.card("one")), /已失效/);
  assert.equal(collectElements(h.card("one"), node => node.props.usage?.status === "ok").length, 1, "额度仍然显示");
  assert.match(textContent(h.card("two")), /套餐到期 2099-01-03 05:07/);
});

test("额度查询失败、失效账号、Free 套餐和面板未打开时都不查询到期时间", async context => {
  const h = accountPanelHarness(context, { ids: ["one", "two", "three"] });
  h.hook.view.accounts[1].invalid = true;
  h.hook.usages = { one: { status: "error", message: "额度暂不可用" }, two: h.usage(), three: h.usage("free") };
  h.render();
  assert.equal(h.calls.length, 0);
  h.props.active = false;
  h.hook.usages = { ...h.hook.usages, one: h.usage() };
  h.render();
  assert.equal(h.calls.length, 0, "面板关闭期间不发起新的查询");
  h.props.active = true;
  h.render();
  assert.deepEqual(h.subscriptionCalls().map(call => call.args.accountId), ["one"]);
});

test("重新打开面板复用到期时间，手动刷新账号额度后重新查询", async context => {
  const h = accountPanelHarness(context);
  h.hook.usages = { one: h.usage() };
  h.render();
  h.subscriptionCalls()[0].resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  await h.settle();
  h.hook.usages = { one: h.usage() };
  h.render();
  assert.equal(h.calls.length, 1, "缓存期内重新读取额度不重复查询");
  assert.match(textContent(h.card("one")), /套餐到期 2099-01-03 05:07/);

  elementProps(h.refreshButton("one")).onPress();
  assert.deepEqual(h.refreshed, ["one"]);
  h.hook.usages = { one: h.usage() };
  h.render();
  assert.equal(h.calls.length, 2, "手动刷新跳过成功缓存");
  h.subscriptionCalls()[1].resolve({ status: "ok", subscriptionExpiresAt: null });
  await h.settle();
  assert.doesNotMatch(textContent(h.card("one")), /套餐到期/);

  h.hook.usages = { one: h.usage("free") };
  h.render();
  assert.equal(h.calls.length, 2);
  assert.doesNotMatch(textContent(h.card("one")), /套餐到期|正在查询/, "降级为 Free 后清除旧的到期时间");
});

test("账号移除后重新添加，移除前发出的订阅查询结果不能覆盖新状态", async context => {
  const h = accountPanelHarness(context);
  h.hook.usages = { one: h.usage() };
  h.render();
  const [early] = h.subscriptionCalls();
  const accounts = h.hook.view.accounts;
  h.hook.view = { ...h.hook.view, accounts: [] };
  h.render();
  h.hook.view = { ...h.hook.view, accounts };
  h.render();
  assert.equal(h.subscriptionCalls().length, 2, "重新添加后重新查询");
  h.subscriptionCalls()[1].resolve({ status: "ok", subscriptionExpiresAt: null });
  await h.settle();
  early.resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  await h.settle();
  assert.doesNotMatch(textContent(h.card("one")), /套餐到期/);
});

test("账号移除后重新添加，不沿用移除前的到期时间和缓存", async context => {
  const h = accountPanelHarness(context);
  h.hook.usages = { one: h.usage() };
  h.render();
  h.subscriptionCalls()[0].resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  await h.settle();
  assert.match(textContent(h.card("one")), /套餐到期 2099-01-03 05:07/);
  const accounts = h.hook.view.accounts;
  h.hook.view = { ...h.hook.view, accounts: [] };
  h.render();
  h.hook.view = { ...h.hook.view, accounts };
  h.render();
  assert.equal(h.subscriptionCalls().length, 2, "缓存随账号一起清除，重新添加后重新查询");
  assert.doesNotMatch(textContent(h.card("one")), /2099-/);
  assert.match(textContent(h.card("one")), /正在查询到期时间/);
});

test("较早发出的订阅查询晚到时，不能覆盖同一账号较新的结果", async context => {
  const h = accountPanelHarness(context);
  h.hook.usages = { one: h.usage() };
  h.render();
  elementProps(h.refreshButton("one")).onPress();
  h.hook.usages = { one: h.usage() };
  h.render();
  const [older, newer] = h.subscriptionCalls();
  newer.resolve({ status: "ok", subscriptionExpiresAt: expiry2099 });
  await h.settle();
  older.resolve({ status: "ok", subscriptionExpiresAt: null });
  await h.settle();
  assert.match(textContent(h.card("one")), /套餐到期 2099-01-03 05:07/);
});

function trackerHarness(context, initialNow = 1_800_000_000_000) {
  const calls = [], states = [];
  let now = initialNow;
  const { createSubscriptionTracker } = createModuleGraph(new URL("../src/OfficialAccountsPanel.tsx", import.meta.url), { stubs: {
    "./components/ui": autoStubModule("ui"),
    "@tabler/icons-react": autoStubModule("icons"),
    "./api": { invoke() {} },
  } }).exports;
  const tracker = createSubscriptionTracker({
    call: (command, args) => { const call = { command, args, ...deferred() }; calls.push(call); return call.promise; },
    onState: (accountId, state) => states.push([accountId, state]),
    now: () => now,
  });
  context.after(() => tracker.dispose());
  return { tracker, calls, states, advance: ms => { now += ms; }, get now() { return now; } };
}

test("到期时间的成功结果缓存 15 分钟，不超过到期时刻，手动刷新和套餐变化会重新查询", async context => {
  const h = trackerHarness(context);
  const inTen = Math.floor(h.now / 1000) + 600;
  void h.tracker.query("a", "1:plus", false); await flush();
  h.calls[0].resolve({ subscriptionExpiresAt: inTen });
  await flush();
  const hitCount = h.calls.length;
  void h.tracker.query("a", "1:plus", false); await flush();
  assert.equal(h.calls.length, hitCount, "缓存期内不重复查询");
  void h.tracker.query("a", "1:plus", true); await flush();
  assert.equal(h.calls.length, hitCount + 1, "手动刷新跳过成功缓存");
  h.calls.at(-1).resolve({ subscriptionExpiresAt: inTen });
  await flush();
  void h.tracker.query("a", "1:pro", false); await flush();
  assert.equal(h.calls.length, hitCount + 2, "套餐变化后重新查询");
  h.calls.at(-1).resolve({ subscriptionExpiresAt: inTen });
  await flush();
  h.advance(601_000);
  void h.tracker.query("a", "1:pro", false); await flush();
  assert.equal(h.calls.length, hitCount + 3, "到期时刻之后缓存失效");
});

test("到期时间查询失败后一分钟内即使手动刷新也不重复请求官方", async context => {
  const h = trackerHarness(context);
  void h.tracker.query("a", "1:plus", false); await flush();
  h.calls[0].reject(new Error("官方订阅接口返回 403"));
  await flush();
  assert.deepEqual(h.states.at(-1), ["a", { subscriptionExpiresAt: null, error: "官方订阅接口返回 403" }]);
  h.advance(59_999);
  void h.tracker.query("a", "1:plus", true); await flush();
  assert.equal(h.calls.length, 1);
  h.advance(1);
  void h.tracker.query("a", "1:plus", false); await flush();
  assert.equal(h.calls.length, 2);
});

test("账号被 forget 或追踪器释放后，在途的订阅查询结果被丢弃", async context => {
  const h = trackerHarness(context);
  void h.tracker.query("a", "1:plus", false); await flush();
  void h.tracker.query("b", "1:plus", false); await flush();
  h.tracker.forget("a");
  h.calls[0].resolve({ subscriptionExpiresAt: 4_000_000_000 });
  await flush();
  assert.deepEqual(h.states.filter(([id]) => id === "a").map(([, state]) => state), ["loading", null]);
  h.tracker.dispose();
  h.calls[1].resolve({ subscriptionExpiresAt: 4_000_000_000 });
  await flush();
  assert.deepEqual(h.states.filter(([id]) => id === "b").map(([, state]) => state), ["loading"]);
});
