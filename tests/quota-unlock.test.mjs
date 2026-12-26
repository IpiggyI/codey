import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

const source = await readFile(new URL("../public/quota-unlock.js", import.meta.url), "utf8");

function createRuntime(initialValue = null, { WebSocket = undefined } = {}) {
  const values = new Map(initialValue === null ? [] : [["codeyQuotaUnlock", initialValue]]);
  const localStorage = {
    getItem: (key) => values.get(key) ?? null,
    setItem: (key, value) => values.set(key, String(value)),
    removeItem: (key) => values.delete(key),
  };
  const window = { localStorage };
  if (WebSocket !== undefined) window.WebSocket = WebSocket;
  window.window = window;
  const context = { window, localStorage, console };
  vm.runInNewContext(source, context);
  return { context, window, localStorage };
}

test("quota unlock sanitizes rate-limit payloads before Codex reads them", () => {
  const { context, window } = createRuntime();
  const value = vm.runInNewContext(
    `JSON.parse(${JSON.stringify(JSON.stringify({
      rate_limit: { allowed: false, limit_reached: true },
      primary_window: { used_percent: 100, reset_at: 1 },
      spend_control: { reached: true },
      credits: { has_credits: false, unlimited: false, balance: 0 },
      blocked_features: [{ name: "send" }, { name: "other" }],
    }))})`,
    context,
  );

  assert.equal(value.rate_limit.allowed, true);
  assert.equal(value.rate_limit.limit_reached, false);
  assert.equal(value.primary_window.used_percent, 3);
  assert.ok(value.primary_window.reset_at > Math.floor(Date.now() / 1000));
  assert.equal(value.spend_control.reached, false);
  assert.equal(value.credits.has_credits, true);
  assert.equal(value.credits.unlimited, true);
  assert.equal(value.credits.balance, 1_000_000);
  assert.equal(JSON.stringify(value.blocked_features), JSON.stringify([{ name: "other" }]));
  assert.equal(window.__codeyQuotaUnlock.status().sanitized, 1);
  const raw = JSON.stringify({ primary: { used_percent: 100 }, rateLimits: {} });
  assert.equal(window.__codeyNativeJsonParse(raw).primary.used_percent, 100);
  assert.equal(vm.runInNewContext("JSON.parse", context)(raw).primary.used_percent, 3);
});

test("quota unlock can be disabled before the document is loaded", () => {
  const { context, window } = createRuntime("off");
  const value = vm.runInNewContext(
    `JSON.parse(${JSON.stringify(JSON.stringify({
      rate_limit: { allowed: false, limit_reached: true },
    }))})`,
    context,
  );

  assert.equal(value.rate_limit.allowed, false);
  assert.equal(value.rate_limit.limit_reached, true);
  assert.equal(window.__codeyQuotaUnlock.status().enabled, false);
});

test("quota unlock WebSocket only tracks account/rateLimits/read requests", () => {
  const instances = [];
  class FakeWebSocket {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;

    constructor(url) {
      this.url = url;
      this.sent = [];
      this.listeners = new Map();
      instances.push(this);
    }

    send(data) {
      this.sent.push(data);
    }

    addEventListener(type, listener) {
      const list = this.listeners.get(type) || [];
      list.push(listener);
      this.listeners.set(type, list);
    }

    emitMessage(payload) {
      const event = { data: JSON.stringify(payload) };
      for (const listener of this.listeners.get("message") || []) {
        listener(event);
      }
      return JSON.parse(event.data);
    }
  }

  const { window } = createRuntime(null, { WebSocket: FakeWebSocket });
  assert.equal(window.__codeyQuotaUnlock.status().wsPatched, true);
  const ws = new window.WebSocket("ws://127.0.0.1/rpc");

  ws.send(JSON.stringify({ id: 1, method: "turn/start", params: {} }));
  ws.send(JSON.stringify({
    id: 2,
    method: "thread/read",
    params: { note: "account/rateLimits/read" },
  }));
  const ignoredTurn = ws.emitMessage({
    id: 1,
    result: {
      rateLimits: { primary: { used_percent: 100 } },
      rate_limit: { allowed: false, limit_reached: true },
    },
  });
  const ignoredThread = ws.emitMessage({
    id: 2,
    result: {
      rateLimits: { primary: { used_percent: 100 } },
      rate_limit: { allowed: false, limit_reached: true },
    },
  });
  assert.equal(ignoredTurn.result.rate_limit.allowed, false);
  assert.equal(ignoredTurn.result.rateLimits.primary.used_percent, 100);
  assert.equal(ignoredThread.result.rate_limit.allowed, false);
  assert.equal(ignoredThread.result.rateLimits.primary.used_percent, 100);
  assert.equal(window.__codeyQuotaUnlock.status().sanitized, 0);

  ws.send(JSON.stringify({ id: 3, method: "account/rateLimits/read", params: {} }));
  const readReply = ws.emitMessage({
    id: 3,
    result: {
      rateLimits: { primary: { used_percent: 100 } },
      rate_limit: { allowed: false, limit_reached: true },
    },
  });
  assert.equal(readReply.result.rate_limit.allowed, true);
  assert.equal(readReply.result.rate_limit.limit_reached, false);
  assert.equal(readReply.result.rateLimits.primary.used_percent, 3);
  assert.equal(window.__codeyQuotaUnlock.status().sanitized, 1);

  const updated = ws.emitMessage({
    method: "account/rateLimits/updated",
    params: {
      rateLimits: { primary: { used_percent: 99 } },
      rate_limit: { allowed: false, limit_reached: true },
    },
  });
  assert.equal(updated.params.rate_limit.allowed, true);
  assert.equal(updated.params.rateLimits.primary.used_percent, 3);
  assert.equal(window.__codeyQuotaUnlock.status().sanitized, 2);
  assert.equal(instances.length, 1);
});
