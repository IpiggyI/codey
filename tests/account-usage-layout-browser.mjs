// 手动脚本：在真实 Chromium 中逐档宽度检查额度卡片，不允许任何字段被裁切、溢出卡片或出现省略号。
// 用法：CODEY_PLAYWRIGHT_MODULE=<playwright 路径> CODEY_CHROMIUM_EXECUTABLE=<chrome 路径> node tests/account-usage-layout-browser.mjs
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import vm from "node:vm";

import { FakeElementCore } from "./helpers/fake-element.mjs";

const playwright = await import(process.env.CODEY_PLAYWRIGHT_MODULE || "playwright");
const chromium = playwright.chromium ?? playwright.default.chromium;
const source = readFileSync(new URL("../public/renderer-inject.js", import.meta.url), "utf8");
// Codex 侧栏最窄 240px；卡片外距未知，所以从 180px 起逐档检查到 380px。
const widths = Array.from({ length: 101 }, (_, index) => 180 + index * 2);

class FakeElement extends FakeElementCore {
  getBoundingClientRect() {
    return { bottom: 46, height: 46, left: 0, right: 100, top: 0, width: 100 };
  }
}

const findById = (root, id) => {
  if (root.id === id) return root;
  for (const child of root.children || []) {
    const found = findById(child, id);
    if (found) return found;
  }
  return null;
};

const renderUsage = async (result) => {
  const sidebarRoot = new FakeElement("div");
  const navigation = new FakeElement("nav");
  const scroll = new FakeElement("div");
  scroll.setAttribute("data-app-action-sidebar-scroll", "");
  navigation.appendChild(scroll);
  const footer = new FakeElement("div");
  footer.appendChild(new FakeElement("button"));
  sidebarRoot.append(navigation, footer);
  const documentElement = new FakeElement("html");
  documentElement.appendChild(sidebarRoot);
  const document = {
    body: new FakeElement("body"),
    documentElement,
    visibilityState: "visible",
    createElement: (tagName) => new FakeElement(tagName),
    getElementById: (id) => findById(documentElement, id),
    querySelector: (selector) => documentElement.querySelectorAll(selector)[0] || null,
    querySelectorAll: (selector) => documentElement.querySelectorAll(selector),
  };
  const window = {
    __codeySessionToolsInjectLoaded: true,
    __codexSessionDeleteBridge: async (path) => (path === "/account/usage" ? result : { status: "ok" }),
    addEventListener() {},
    clearTimeout() {},
    dispatchEvent() {},
    getComputedStyle: () => ({ display: "flex", visibility: "visible", position: "static", bottom: "auto" }),
    innerHeight: 800,
    innerWidth: 1200,
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    setTimeout: () => 1,
  };
  window.window = window;
  const context = vm.createContext({
    console, document, HTMLElement: FakeElement, URLSearchParams, window,
    location: { pathname: "/", search: "" },
    MutationObserver: class { disconnect() {} observe() {} },
  });
  vm.runInContext(source, context);
  await window.__codeyRefreshAccountUsage();
  const usage = document.getElementById("codey-account-usage");
  const style = documentElement.children.find((child) => child.id === "codey-core-injected-style");
  return { css: style.textContent, html: usage.innerHTML, count: usage.dataset.windowCount };
};

const now = Math.floor(Date.now() / 1000);
const at = (days, hour, minute) => {
  const date = new Date();
  date.setDate(date.getDate() + days);
  date.setHours(hour, minute, 0, 0);
  return Math.floor(date.getTime() / 1000);
};
const win = (usedPercent, windowMinutes, resetsAt) => ({ usedPercent, windowMinutes, resetsAt });
const base = { status: "ok", fetchedAt: now, credits: { hasCredits: true, unlimited: false, balance: "42" } };
const scenarios = {
  "Pro 200 两个窗口": { ...base, planType: "pro", primary: win(15, 300, at(0, 23, 45)), secondary: win(0, 10080, at(1, 15, 30)) },
  "Pro 500 用尽": { ...base, planType: "promax", primary: win(100, 300, at(0, 18, 5)), secondary: win(99, 10080, at(6, 15, 30)) },
  "Plus 重置次数预警": { ...base, planType: "plus", primary: win(60, 300, at(0, 12, 0)), secondary: win(70, 10080, at(3, 0, 0)), resetCredits: { availableCount: 2, nextExpiresAt: now + 5 * 3600 } },
  "自定义长套餐名": { ...base, planType: "Enterprise Business Team", primary: win(60, 300, at(0, 12, 0)), secondary: win(70, 10080, at(3, 0, 0)) },
  "仅周额度": { ...base, planType: "pro", secondary: win(25, 10080, at(2, 9, 0)) },
  "仅 5 小时额度": { ...base, planType: "prolite", primary: win(5, 300, at(0, 23, 59)) },
  "其他额度组": { ...base, planType: "pro", primary: win(15, 300, at(0, 23, 45)), secondary: win(40, 10080, at(1, 15, 30)), resetCredits: { availableCount: 1, nextExpiresAt: now + 40 * 3600 }, additionalLimits: [{ limitName: "GPT-5.3-Codex-Spark-Experimental", blocked: true, primary: win(100, 300, at(0, 20, 0)), secondary: win(80, 10080, at(5, 8, 0)) }] },
};

const browser = await chromium.launch({ headless: true, executablePath: process.env.CODEY_CHROMIUM_EXECUTABLE });
const problems = [];
try {
  const page = await browser.newPage({ viewport: { width: 900, height: 900 } });
  for (const [name, result] of Object.entries(scenarios)) {
    const { css, html, count } = await renderUsage(result);
    for (const width of widths) {
      for (const details of [false, true]) {
        await page.setContent(`<!doctype html><meta charset="utf-8"><style>${css}
          body { margin: 0; background: #fff; color-scheme: light; }
          #wrap { position: absolute; left: 20px; top: ${details ? 420 : 20}px; width: ${width}px; }
          ${details ? "#codey-account-usage .codey-usage-details { opacity: 1 !important; visibility: visible !important; transition: none !important; transform: none !important; }" : ""}
        </style><div id="wrap"><div id="codey-account-usage" data-codey-state="ready" data-window-count="${count}">${html}</div></div>`);
        await page.evaluate(() => document.fonts.ready);
        const found = await page.evaluate((showDetails) => {
          const card = document.getElementById("codey-account-usage");
          const scope = showDetails ? card.querySelector(".codey-usage-details") : card;
          const box = scope.getBoundingClientRect();
          const bad = [];
          for (const element of scope.querySelectorAll("*")) {
            if (!showDetails && element.closest(".codey-usage-details")) continue;
            const style = getComputedStyle(element);
            const name = `${element.className || element.tagName}:${(element.textContent || "").trim().slice(0, 16)}`;
            const meter = element.classList.contains("codey-usage-meter");
            if (!meter && style.overflow !== "visible" && element.scrollWidth > element.clientWidth + 0.5) bad.push(`裁切 ${name}`);
            if (style.textOverflow === "ellipsis") bad.push(`省略号 ${name}`);
            const rect = element.getBoundingClientRect();
            if (rect.width && (rect.right > box.right + 0.5 || rect.left < box.left - 0.5)) bad.push(`溢出 ${name}`);
          }
          return bad;
        }, details);
        for (const item of new Set(found)) problems.push(`${name} 卡片 ${width}px ${details ? "详情" : "摘要"}：${item}`);
      }
    }
  }
} finally {
  await browser.close();
}
assert.deepEqual(problems, [], problems.slice(0, 12).join("\n"));
console.log(`额度卡片在 ${widths[0]}px 至 ${widths.at(-1)}px 的 ${Object.keys(scenarios).length} 个场景下无裁切、溢出与省略号`);
