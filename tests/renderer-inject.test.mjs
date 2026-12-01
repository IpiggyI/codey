import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import vm from "node:vm";

import { FakeElementCore } from "./helpers/fake-element.mjs";

const source = readFileSync(new URL("../public/renderer-inject.js", import.meta.url), "utf8");
const bridgeSource = readFileSync(new URL("../public/codey-bridge.js", import.meta.url), "utf8");

class FakeElement extends FakeElementCore {}

const createRuntime = ({ styleSheets = [] } = {}) => {
  const timers = new Map();
  let nextTimer = 0;
  const subscribers = [];
  const mutationObservers = [];
  const body = new FakeElement("body", { connected: true });
  const documentElement = body.appendChild(new FakeElement("html"));
  const document = {
    body,
    styleSheets,
    visibilityState: "visible",
    documentElement,
    querySelector() {
      return null;
    },
    querySelectorAll(selector) {
      if (selector === "header") return [];
      if (selector === "nav") return [];
      return documentElement.querySelectorAll(selector);
    },
    createElement(tagName) {
      return new FakeElement(tagName);
    },
    getElementById(id) {
      return documentElement.querySelector(`#${id}`) || body.querySelector(`#${id}`);
    },
  };
  const window = {
    __codeyNativeModelSelectionOnly: false,
    __codeySessionToolsInjectLoaded: true,
    addEventListener() {},
    clearTimeout(id) {
      timers.delete(id);
    },
    dispatchEvent() {},
    getComputedStyle() {
      return { display: "flex", visibility: "visible" };
    },
    localStorage: {
      getItem() { return null; },
      key() { return null; },
      length: 0,
      setItem() {},
    },
    setTimeout(callback, delay) {
      nextTimer += 1;
      timers.set(nextTimer, { callback, delay });
      return nextTimer;
    },
  };
  window.window = window;
  const context = vm.createContext({
    console,
    document,
    HTMLElement: FakeElement,
    location: { pathname: "/", search: "" },
    MutationObserver: class {
      constructor(handler) {
        this.handler = handler;
        this.options = null;
        this.target = null;
        mutationObservers.push(this);
      }
      disconnect() {}
      observe(target, options) {
        this.target = target;
        this.options = options;
      }
    },
    URLSearchParams,
    window,
  });
  vm.runInContext(bridgeSource, context);
  window.__codeyMutationDispatcher = {
    snapshot: () => ({ observerInstalled: true }),
    subscribe(handler, options) {
      const entry = { handler, options, disconnected: false };
      subscribers.push(entry);
      return () => {
        entry.disconnected = true;
      };
    },
  };
  vm.runInContext(source, context);
  timers.clear();
  const bootstrap = subscribers.find(({ options }) => (
    options.attributeFilter?.includes("data-app-action-sidebar-scroll")
  ));
  assert.ok(bootstrap, "renderer bootstrap should subscribe to shared mutations");
  const subagent = subscribers.find(({ handler }) => handler.name === "onSubagentHeaderMutations");
  return { body, bootstrap, document, documentElement, subagent, subscribers, timers, window };
};

const attributeMutation = (target, attributeName) => ({
  attributeName,
  target,
  type: "attributes",
  addedNodes: [],
  removedNodes: [],
});

const childListMutation = (target, addedNodes = [], removedNodes = []) => ({
  target,
  type: "childList",
  addedNodes,
  removedNodes,
});

test("streaming childList changes inside a mounted turn skip selector scans", () => {
  const runtime = createRuntime();
  const turn = runtime.body.appendChild(new FakeElement("div", {
    attributes: { "data-turn-key": "turn-1" },
  }));
  const content = turn.appendChild(new FakeElement("div"));
  const added = new FakeElement("span");
  let scans = 0;
  const scan = (selector) => {
    scans += 1;
    return null;
  };
  content.querySelector = scan;
  added.querySelector = scan;
  added.matches = (selector) => {
    scans += 1;
    return false;
  };

  runtime.bootstrap.handler([childListMutation(content, [added])]);

  assert.equal(scans, 0);
  assert.equal(runtime.timers.size, 0);
});

test("turn-external sidebar and navigation rail changes still schedule probes", () => {
  const runtime = createRuntime();
  const sidebarRoot = runtime.body.appendChild(new FakeElement("div"));
  const sidebarMarker = new FakeElement("div", {
    attributes: { "data-app-action-sidebar-scroll": "" },
  });
  sidebarRoot.querySelector = (selector) => (
    selector.includes("data-app-action-sidebar-scroll") ? sidebarMarker : null
  );
  runtime.bootstrap.handler([childListMutation(sidebarRoot, [sidebarMarker])]);
  assert.equal(runtime.timers.size, 1);
  assert.ok([...runtime.timers.values()].some(({ delay }) => delay === 60));

  runtime.timers.clear();
  const rail = runtime.body.appendChild(new FakeElement("nav", {
    attributes: { "data-app-navigation-rail": "true" },
  }));
  const railChild = rail.appendChild(new FakeElement("button"));
  runtime.bootstrap.handler([childListMutation(rail, [railChild])]);
  assert.equal(runtime.timers.size, 1);
});

test("turn-external attribute changes still process navigation rail and sidebar updates", () => {
  const runtime = createRuntime();
  const rail = runtime.body.appendChild(new FakeElement("nav", {
    attributes: { "data-app-navigation-rail": "true" },
  }));
  runtime.bootstrap.handler([attributeMutation(rail)]);
  assert.equal(runtime.timers.size, 1);

  runtime.timers.clear();
  const sidebar = runtime.body.appendChild(new FakeElement("nav", {
    attributes: { "data-app-action-sidebar-scroll": "" },
  }));
  runtime.bootstrap.handler([attributeMutation(sidebar)]);
  assert.equal(runtime.timers.size, 1);
});

test("turn-external prompt-like wrappers still run the bootstrap probe", () => {
  const runtime = createRuntime();
  const wrapper = runtime.body.appendChild(new FakeElement("section"));
  const prompt = new FakeElement("div", {
    attributes: { "data-app-action-sidebar-thread-id": "thread-1" },
  });
  wrapper.querySelector = (selector) => (
    selector.includes("data-app-action-sidebar-thread-id") ? prompt : null
  );

  runtime.bootstrap.handler([childListMutation(runtime.body, [wrapper])]);

  assert.equal(prompt.getAttribute("data-app-action-sidebar-thread-id"), "thread-1");
  assert.equal(runtime.timers.size, 1);
});

test("subagent header subscriber declares the attributes it reacts to", () => {
  const runtime = createRuntime();
  assert.ok(runtime.subagent, "subagent headers should subscribe to shared mutations");
  assert.equal(runtime.subagent.options.attributes, true);
  assert.deepEqual([...runtime.subagent.options.attributeFilter].sort(), ["aria-label", "class"]);

  const header = runtime.body.appendChild(new FakeElement("div"));
  header.className = "h-12 shrink-0 border-b";
  header.matches = (selector) => selector === ".h-12.shrink-0.border-b";
  header.closest = (selector) => (selector === ".h-12.shrink-0.border-b" ? header : null);
  runtime.subagent.handler([attributeMutation(header)]);
  assert.ok([...runtime.timers.values()].some(({ delay }) => delay === 60));
});

test("hover data-state transitions stay no-ops while open menus sync data-codey-open-within", () => {
  const runtime = createRuntime();
  const rowGroup = runtime.documentElement.appendChild(new FakeElement("div", {
    attributes: { class: "group group/project-source" },
  }));
  const buttonContainer = rowGroup.appendChild(new FakeElement("div", {
    attributes: { class: "has-[button[data-state=open]]:opacity-100" },
  }));
  const tooltipTrigger = rowGroup.appendChild(new FakeElement("span", {
    attributes: { "data-state": "closed" },
  }));
  const menuButton = buttonContainer.appendChild(new FakeElement("button", {
    attributes: { "data-state": "closed" },
  }));

  tooltipTrigger.setAttribute("data-state", "delayed-open");
  runtime.bootstrap.handler([attributeMutation(tooltipTrigger, "data-state")]);
  assert.equal(rowGroup.hasAttribute("data-codey-open-within"), false);
  assert.equal(buttonContainer.hasAttribute("data-codey-open-within"), false);
  assert.equal(runtime.timers.size, 0);

  tooltipTrigger.setAttribute("data-state", "closed");
  runtime.bootstrap.handler([attributeMutation(tooltipTrigger, "data-state")]);
  assert.equal(rowGroup.hasAttribute("data-codey-open-within"), false);
  assert.equal(runtime.timers.size, 0);

  menuButton.setAttribute("data-state", "open");
  runtime.bootstrap.handler([attributeMutation(menuButton, "data-state")]);
  assert.equal(rowGroup.getAttribute("data-codey-open-within"), "");
  assert.equal(buttonContainer.getAttribute("data-codey-open-within"), "");

  menuButton.setAttribute("data-state", "closed");
  runtime.bootstrap.handler([attributeMutation(menuButton, "data-state")]);
  assert.equal(rowGroup.hasAttribute("data-codey-open-within"), false);
  assert.equal(buttonContainer.hasAttribute("data-codey-open-within"), false);

  const insertedWrapper = new FakeElement("div");
  const nestedButtonHost = insertedWrapper.appendChild(new FakeElement("div", {
    attributes: { class: "has-[button[data-state=open]]:opacity-100" },
  }));
  const nestedOpenButton = nestedButtonHost.appendChild(new FakeElement("button", {
    attributes: { "data-state": "open" },
  }));
  rowGroup.appendChild(insertedWrapper);
  runtime.bootstrap.handler([childListMutation(rowGroup, [insertedWrapper], [])]);
  assert.equal(rowGroup.getAttribute("data-codey-open-within"), "");
  assert.equal(nestedButtonHost.getAttribute("data-codey-open-within"), "");
  assert.equal(nestedOpenButton.getAttribute("data-state"), "open");

  insertedWrapper.remove();
  runtime.bootstrap.handler([childListMutation(rowGroup, [], [insertedWrapper])]);
  assert.equal(rowGroup.hasAttribute("data-codey-open-within"), false);
  assert.equal(nestedButtonHost.hasAttribute("data-codey-open-within"), false);
});

test("runtime stylesheet fallback rewrites unpatched link stylesheets and skips pre-patched ones", () => {
  const head = new FakeElement("head", { connected: true });
  const unpatchedLink = head.appendChild(new FakeElement("link", {
    attributes: {
      rel: "stylesheet",
      href: "app://-/assets/async/e77f816560c6.css",
    },
  }));
  const prePatchedLink = head.appendChild(new FakeElement("link", {
    attributes: {
      rel: "stylesheet",
      href: "app://-/assets/async/166572aa20c2.css",
    },
  }));
  const unpatchedSheet = {
    ownerNode: unpatchedLink,
    disabled: false,
    cssRules: [
      {
        selectorText: ".group-has-\\[\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([data-state=\"open\"]) *)",
        cssText: ".group-has-\\[\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([data-state=\"open\"]) *) { opacity: 1; }",
      },
      {
        selectorText: ".group-has-\\[\\[aria-expanded\\=true\\]\\,\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([aria-expanded=\"true\"], [data-state=\"open\"]) *)",
        cssText: ".group-has-\\[\\[aria-expanded\\=true\\]\\,\\[data-state\\=open\\]\\]\\:opacity-100:is(:where(.group):has([aria-expanded=\"true\"], [data-state=\"open\"]) *) { opacity: 1; }",
      },
      {
        selectorText: ".has-\\[button\\[data-state\\=open\\]\\]\\:opacity-100:has(:is(button[data-state=\"open\"]))",
        cssText: ".has-\\[button\\[data-state\\=open\\]\\]\\:opacity-100:has(:is(button[data-state=\"open\"])) { opacity: 1; }",
      },
    ],
  };
  const prePatchedSheet = {
    ownerNode: prePatchedLink,
    disabled: false,
    cssRules: [
      {
        selectorText: ":where(.card-abc123)[data-codey-open-within]",
        cssText: ":where(.card-abc123)[data-codey-open-within] { opacity: 1 !important; }",
      },
      {
        selectorText: ":root",
        cssText: ":root { --codey-css-open-state-has-patched: 1; }",
      },
    ],
  };

  createRuntime({ styleSheets: [unpatchedSheet, prePatchedSheet] });

  assert.equal(unpatchedSheet.disabled, true);
  assert.equal(unpatchedLink.parentElement, null);
  assert.equal(prePatchedSheet.disabled, false);
  assert.equal(prePatchedLink.getAttribute("data-codey-open-state-patched"), "true");
  const replacementStyle = head.children.find((child) => child.tagName === "STYLE");
  assert.ok(replacementStyle, "unpatched <link> should be replaced with a <style>");
  assert.equal(replacementStyle.getAttribute("data-href"), "app://-/assets/async/e77f816560c6.css");
  assert.doesNotMatch(replacementStyle.textContent, /:has\([^)]*data-state/);
  assert.match(replacementStyle.textContent, /:where\(\.group\)\[data-codey-open-within\]/);
  assert.match(
    replacementStyle.textContent,
    /:where\(\.group\):is\(:has\(\[aria-expanded=true\]\),\[data-codey-open-within\]\)/,
  );
  assert.match(
    replacementStyle.textContent,
    /\.has-\\\[button\\\[data-state\\=open\\\]\\\]\\:opacity-100\[data-codey-open-within\]/,
  );
});

test("runtime stylesheet fallback keeps :not(:has()) balanced and leaves codey-owned styles untouched", () => {
  const head = new FakeElement("head", { connected: true });
  const notHasRule = "[data-codey-session-menu]:not(:focus-within):not(:has([data-state=\"open\"])) { opacity: 1; }";
  const popoverRule = "#codey-session-delete-popover { position: fixed; }";
  const makeStyle = (id) => {
    const style = head.appendChild(new FakeElement("style"));
    style.setAttribute("id", id);
    style.textContent = `${notHasRule}\n${popoverRule}`;
    return {
      style,
      sheet: {
        ownerNode: style,
        disabled: false,
        cssRules: [
          { selectorText: "[data-codey-session-menu]:not(:focus-within):not(:has([data-state=\"open\"]))", cssText: notHasRule },
          { selectorText: "#codey-session-delete-popover", cssText: popoverRule },
        ],
      },
    };
  };
  const codey = makeStyle("codey-injected-style");
  const foreign = makeStyle("foreign-style");

  createRuntime({ styleSheets: [codey.sheet, foreign.sheet] });

  assert.equal(codey.style.textContent, `${notHasRule}\n${popoverRule}`);
  assert.equal(codey.style.getAttribute("data-codey-open-state-patched"), null);
  assert.match(
    foreign.style.textContent,
    /:not\(:focus-within\):not\(\[data-codey-open-within\]\) \{/,
  );
  assert.match(foreign.style.textContent, /#codey-session-delete-popover \{/);
});

test("open-within sync remains active after session tools disconnect bootstrap and adapts to renamed bundle classes", async () => {
  const prePatchedLink = new FakeElement("link", {
    attributes: {
      rel: "stylesheet",
      href: "app://-/assets/async/future-bundle-99aabbcc.css",
    },
  });
  const prePatchedSheet = {
    ownerNode: prePatchedLink,
    disabled: false,
    cssRules: [
      {
        selectorText: ":where(.threadCard-Zx98Ab)[data-codey-open-within], :where(.threadCard-Zx98Ab > *)[data-codey-open-within]",
        cssText: ":where(.threadCard-Zx98Ab)[data-codey-open-within], :where(.threadCard-Zx98Ab > *)[data-codey-open-within] { content-visibility: visible; }",
      },
      {
        selectorText: ":root",
        cssText: ":root { --codey-css-open-state-has-patched: 1; }",
      },
    ],
  };
  const runtime = createRuntime({ styleSheets: [prePatchedSheet] });
  await runtime.window.__codeyLoadSessionTools();

  assert.equal(runtime.bootstrap.disconnected, true, "bootstrap observer should disconnect once session tools load");
  const openStateSubscriber = runtime.subscribers.find(
    (entry) => entry !== runtime.bootstrap && !entry.disconnected && entry.options.attributeFilter?.includes("data-state"),
  );
  assert.ok(openStateSubscriber, "dedicated open-state observer should stay subscribed after bootstrap disconnects");

  const customCard = runtime.documentElement.appendChild(new FakeElement("div", {
    attributes: { class: "threadCard-Zx98Ab group/future-sidebar" },
  }));
  const cardChild = customCard.appendChild(new FakeElement("div", {
    attributes: { class: "has-[[data-state=open]]:bg-primary-ghost-hover" },
  }));
  const buttonHost = cardChild.appendChild(new FakeElement("div", {
    attributes: { class: "has-[button[data-state=open]]:bg-primary-ghost-hover" },
  }));
  const menuButton = buttonHost.appendChild(new FakeElement("button", {
    attributes: { "data-state": "closed" },
  }));

  menuButton.setAttribute("data-state", "open");
  openStateSubscriber.handler([attributeMutation(menuButton, "data-state")]);

  assert.equal(customCard.getAttribute("data-codey-open-within"), "");
  assert.equal(cardChild.getAttribute("data-codey-open-within"), "");
  assert.equal(buttonHost.getAttribute("data-codey-open-within"), "");

  menuButton.setAttribute("data-state", "closed");
  openStateSubscriber.handler([attributeMutation(menuButton, "data-state")]);

  assert.equal(customCard.hasAttribute("data-codey-open-within"), false);
  assert.equal(cardChild.hasAttribute("data-codey-open-within"), false);
  assert.equal(buttonHost.hasAttribute("data-codey-open-within"), false);
});

test("harvests pre-patched open-within classes from :root metadata without walking earlier cssRules", () => {
  const prePatchedLink = new FakeElement("link", {
    attributes: {
      rel: "stylesheet",
      href: "app://-/assets/async/meta-patched-11223344.css",
    },
  });
  const encodedMeta = encodeURIComponent(JSON.stringify({
    d: ["customMetaGroup"],
    a: ["has-meta-any"],
    b: ["has-meta-button"],
  }));
  let earlierRuleReads = 0;
  const untouchedRule = {
    get selectorText() {
      earlierRuleReads += 1;
      return ".unused";
    },
    get cssText() {
      earlierRuleReads += 1;
      return ".unused { color: red; }";
    },
  };
  const prePatchedSheet = {
    ownerNode: prePatchedLink,
    disabled: false,
    cssRules: [
      untouchedRule,
      untouchedRule,
      {
        selectorText: ":root",
        cssText: `:root { --codey-css-open-state-has-patched: 1; --codey-open-within-classes: "${encodedMeta}"; }`,
      },
    ],
  };
  const runtime = createRuntime({ styleSheets: [prePatchedSheet] });
  assert.equal(earlierRuleReads, 0, "O(1) :root metadata must avoid scanning earlier CSS rules");

  const card = runtime.documentElement.appendChild(new FakeElement("div", {
    attributes: { class: "customMetaGroup" },
  }));
  const anyHost = card.appendChild(new FakeElement("div", {
    attributes: { class: "has-meta-any" },
  }));
  const btnHost = anyHost.appendChild(new FakeElement("div", {
    attributes: { class: "has-meta-button" },
  }));
  const trigger = btnHost.appendChild(new FakeElement("button", {
    attributes: { "data-state": "open" },
  }));
  runtime.bootstrap.handler([attributeMutation(trigger, "data-state")]);
  assert.equal(card.getAttribute("data-codey-open-within"), "");
  assert.equal(anyHost.getAttribute("data-codey-open-within"), "");
  assert.equal(btnHost.getAttribute("data-codey-open-within"), "");
});

