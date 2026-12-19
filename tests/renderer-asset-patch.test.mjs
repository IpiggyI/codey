import assert from "node:assert/strict";
import test from "node:test";
import { runInNewContext } from "node:vm";
import { readFile } from "node:fs/promises";

import { loadStartupPatchTemplate } from "./helpers/startup-patch.mjs";

async function loadRendererPatch(options) {
  const records = [];
  const context = {
    console: { error() {} }, URL, BigInt, Map, Set,
    __codeyPatchLog: (record) => records.push(JSON.parse(record)),
  };
  runInNewContext(await loadStartupPatchTemplate(options), context);
  assert.equal(context.__codeyRendererPatchInstalled, true);
  return { patch: context.__codeyRendererPatchEntry, records, context };
}

const entitlementSource = await readFile(
  new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8",
);

const ultraQuerySource = await readFile(
  new URL("./fixtures/codex-ultra-model-query.js", import.meta.url), "utf8",
);

function ultraQuery(source, { custom, caller, gate, efforts }) {
  const calls = [];
  const query = runInNewContext(source, {
    di: undefined, qSn: () => [], kio: "efforts", yio: "models", Lg: "gate",
    cg: "hosts", Ms: { FIVE_MINUTES: 300000 }, xio: (options) => options,
  });
  const result = query({
    additionalAvailableModels: [], authMethod: "apikey", enabledReasoningEfforts: efforts,
    hostId: "local", includeUltraReasoningEffort: caller, isCustomModelProvider: custom,
    modelCatalogPath: "catalog.json", modelProvider: "provider",
  }, {
    get: (key, id) => {
      calls.push([key, id]);
      if (key === "gate") return gate;
      if (key === "efforts") return new Set(["high"]);
      if (key === "hosts") return ["local"];
      return { availableModels: new Set(), useHiddenModels: false };
    },
  });
  return { selected: result.select({ data: [] }), calls };
}

test("custom provider Ultra bypasses the official gate and preserves caller and user settings", async () => {
  const { patch, records } = await loadRendererPatch();
  const patched = patch("app://-/assets/app-initial-ultra.js", ultraQuerySource);
  assert.equal(typeof patched, "string");
  assert.deepEqual(records, []);
  for (const caller of [false, true]) {
    for (const gate of [false, true]) {
      for (const efforts of [undefined, ["low", "ultra"]]) {
        const { selected, calls } = ultraQuery(patched, { custom: true, caller, gate, efforts });
        assert.equal(selected.includeUltraReasoningEffort, caller);
        assert.deepEqual([...selected.enabledReasoningEfforts], efforts ? [...efforts, "persistent"] : ["high"]);
        assert.equal(calls.some(([key]) => key === "gate"), false);
      }
    }
  }
});

test("non-custom providers keep the official Ultra gate", async () => {
  const { patch } = await loadRendererPatch();
  const patched = patch("app://-/assets/app-initial-ultra.js", ultraQuerySource);
  for (const caller of [false, true]) {
    for (const gate of [false, true]) {
      const options = { custom: false, caller, gate };
      assert.equal(ultraQuery(patched, options).selected.includeUltraReasoningEffort, caller && gate);
      assert.deepEqual(ultraQuery(patched, options).calls, ultraQuery(ultraQuerySource, options).calls);
    }
  }
});

test("a mismatched Ultra anchor preserves the source, records failure and skips only this item", async () => {
  const { patch, records } = await loadRendererPatch();
  const drifted = ultraQuerySource.replace("S=a&&d(", "S=a||d(");
  const first = patch("app://-/assets/app-initial-drifted.js", drifted);
  assert.match(first, /\/\*codey-hosted-model-list\*\//);
  assert.doesNotMatch(first, /codey-third-party-ultra/);
  const patched = patch("app://-/assets/app-initial-other.js", drifted + ";" + entitlementSource);
  assert.match(patched, /\/\*codey-hosted-model-list\*\//);
  assert.doesNotMatch(patched, /codey-third-party-ultra/);
  assert.match(patched, /if\(null==t\)return!0/);
  assert.equal(records.length, 2);
  assert.ok(records.every(({ operation, context }) =>
    operation === "renderer_patch:third-party Ultra reasoning" && context.matchCount === 0));
});


const ultraQuery1103Source = await readFile(
  new URL("./fixtures/codex-ultra-model-query-26.1103.js", import.meta.url), "utf8",
);

// Codex 26.1103 derives the custom provider flag from the host config instead of an argument.
function ultraQuery1103(source, { custom, caller, gate, efforts }) {
  const calls = [];
  const query = runInNewContext(source, {
    a: { bo: () => false }, c: { Dj: "hosts" }, C: { o: () => [] },
    d: { Y$: (config) => config, cc: (config) => config?.custom === true },
    f: {}, g: { fI: "local" }, i: { a: (options) => options }, j: { pN: "efforts" },
    m: { dK: "daybreak" }, p: { i: "daybreakSession" }, s: { V: () => ({}) },
    v: { JW: "gate" }, w: { D: { FIVE_MINUTES: 300000 } }, x: { t: "models" }, y: { I2: "config" },
  });
  const result = query({
    additionalAvailableModels: [], authMethod: "apikey", enabledReasoningEfforts: efforts,
    hostId: "local", includeUltraReasoningEffort: caller,
  }, {
    get: (key, id) => {
      calls.push([key, id]);
      if (key === "gate") return gate;
      if (key === "config") return { data: { config: { custom, model_provider: "provider" } } };
      if (key === "efforts") return new Set(["high"]);
      if (key === "hosts") return ["local"];
      return { availableModels: new Set(), useHiddenModels: false };
    },
  });
  return { selected: result.select({ data: [] }), calls };
}

test("Codex 26.1103 custom provider Ultra bypasses the official gate", async () => {
  const { patch, records } = await loadRendererPatch();
  const patched = patch("app://-/assets/async/870918.5e1155e232.js", ultraQuery1103Source);
  assert.equal(typeof patched, "string");
  assert.deepEqual(records, []);
  for (const caller of [false, true]) {
    for (const gate of [false, true]) {
      for (const efforts of [undefined, ["low", "ultra"]]) {
        const { selected, calls } = ultraQuery1103(patched, { custom: true, caller, gate, efforts });
        assert.equal(selected.includeUltraReasoningEffort, caller);
        assert.equal(selected.isCustomModelProvider, true);
        assert.deepEqual([...selected.enabledReasoningEfforts], efforts ? [...efforts, "persistent"] : ["high"]);
        assert.equal(calls.some(([key]) => key === "gate"), false);
      }
      const options = { custom: false, caller, gate };
      assert.equal(ultraQuery1103(patched, options).selected.includeUltraReasoningEffort, caller && gate);
      assert.deepEqual(ultraQuery1103(patched, options).calls, ultraQuery1103(ultraQuery1103Source, options).calls);
    }
  }
});

const nativeModelAccessSource = [
  "const includeUltraReasoningEffort=!0;",
  "function visible({additionalAvailableModels:e,apiKeyDaybreakSupported:t,authMethod:n,availableModels:r,hasConfiguredModelCatalog:i,isCustomModelProvider:a,model:o,useHiddenModels:s}){",
  "let c=o.availableAccessPrograms?.cyber;return n===`apikey`&&!t&&c!=null&&c.length>0&&!c.includes(`standard`)?!1:",
  "e?.has(o.model)===!0||o.model!==`codex-auto-review`&&(i&&!o.hidden||",
  "(s&&!a&&n!==`amazonBedrock`?r.has(o.model)||n===`apikey`&&t&&!o.hidden&&c?.some(e=>e!==`standard`)===!0:!o.hidden))}",
].join("");

for (const gate of ["model allowlist", "model visibility"]) {
  test(`Codex 26.1013 native model access skips the ${gate} patch`, async () => {
    const { patch, records } = await loadRendererPatch();
    assert.equal(patch("app://-/assets/app-initial-native-models.js", nativeModelAccessSource), null);
    assert.deepEqual(records.filter(({ operation }) => operation === `renderer_patch:${gate}`), []);
    const visible = runInNewContext(`${nativeModelAccessSource};visible`);
    const options = {
      additionalAvailableModels: new Set(), apiKeyDaybreakSupported: false,
      authMethod: "apikey", availableModels: new Set(), hasConfiguredModelCatalog: false,
      isCustomModelProvider: true, model: { model: "provider-model", hidden: false },
      useHiddenModels: true,
    };
    assert.equal(visible(options), true);
    assert.equal(visible({ ...options, authMethod: "chatgpt" }), true);
    assert.equal(visible({ ...options, model: { ...options.model, hidden: true } }), false);
    assert.equal(visible({ ...options, isCustomModelProvider: false, authMethod: "chatgpt" }), false);
    assert.equal(visible({ ...options, isCustomModelProvider: false, authMethod: "chatgpt",
      availableModels: new Set(["provider-model"]) }), true);
    assert.equal(visible({ ...options, model: { ...options.model,
      availableAccessPrograms: { cyber: ["restricted"] } } }), false);
    assert.equal(visible({ ...options, apiKeyDaybreakSupported: true,
      model: { ...options.model, availableAccessPrograms: { cyber: ["restricted"] } } }), true);
  });
}

test("Codex 26.1013 native model recognition follows renamed bindings", async () => {
  const { patch, records } = await loadRendererPatch();
  const renamed = nativeModelAccessSource.replace(/\b[aceinorst]\b/g, (name) => `$${name}`);
  assert.equal(patch("app://-/assets/app-initial-renamed-models.js", renamed), null);
  assert.deepEqual(records, []);
});

test("Codex 26.1013 model gates still report incompatible provider and visibility conditions", async () => {
  for (const source of [
    nativeModelAccessSource.replace("s&&!a", "s&&a"),
    nativeModelAccessSource.replace(":!o.hidden))", ":o.hidden))"),
    nativeModelAccessSource.replace("r.has(o.model)", "r.has(other.model)"),
  ]) {
    const { patch, records } = await loadRendererPatch();
    assert.equal(patch("app://-/assets/app-initial-incompatible-models.js", source), null);
    assert.deepEqual(records.map(({ operation }) => operation), [
      "renderer_patch:model allowlist",
      "renderer_patch:model visibility",
    ]);
    assert.ok(records.every(({ context }) => context.matchCount === 0));
  }
});

test("the renderer patch loads without Node, Electron or a DOM", async () => {
  const { patch, context, records } = await loadRendererPatch();
  assert.equal(context.process, undefined);
  assert.equal(context.window, undefined);
  assert.equal(context.document, undefined);
  const patched = patch("app://-/assets/app-shared-current.js", entitlementSource);
  assert.match(patched, /if\(null==t\)return!0/);
  assert.deepEqual(records, []);
  assert.equal(patch(null, entitlementSource), null);
  assert.equal(patch("app://-/assets/app-shared-current.js", null), null);
  assert.equal(patch("app://-/assets/app-shared-current.js", "const untouched=1"), null);
});

test("browser interception and the page entry share the local asset list", async () => {
  const { patch } = await loadRendererPatch();
  for (const name of ["app-initial", "app-primary", "app-shared", "codex-composer-adapter",
    "initialize-app-host-services", "general-settings", "model-list-filter", "windows-model-controls",
    "use-service-tier-settings", "read-service-tier-for-request", "subagent-activity-chip-group"]) {
    assert.match(patch(`app://-/assets/${name}-current.js?version=2`, entitlementSource), /return!0/);
  }
  assert.equal(patch("app://-/assets/custom-entry.js", entitlementSource), null);
  assert.equal(patch("https://example.invalid/assets/app-initial.js", entitlementSource), null);
  const slim = await loadRendererPatch({ disablePet: true });
  for (const name of ["appearance-settings", "pet-settings", "pets-settings"]) {
    assert.equal(patch(`app://-/assets/${name}-current.js`, entitlementSource), null);
    assert.match(slim.patch(`app://-/assets/${name}-current.js`, entitlementSource), /return!0/);
  }
});

test("a drifted gate skips only itself and repeated failures stay deduplicated", async () => {
  const { patch, records } = await loadRendererPatch();
  const source = 'const markers="useHiddenModels: availableModels: includeUltraReasoningEffort amazonBedrock";'
    + entitlementSource;
  for (const url of [
    "app://-/assets/app-initial-current.js",
    "app://-/assets/app-shared-current.js",
  ]) {
    const patched = patch(url, source);
    assert.ok(patched.startsWith('const markers="useHiddenModels:'));
    assert.match(patched, /if\(null==t\)return!0/);
  }
  assert.deepEqual(records.map(({ operation }) => operation), [
    "renderer_patch:model allowlist",
    "renderer_patch:model visibility",
    "renderer_patch:model allowlist",
    "renderer_patch:model visibility",
  ]);
  assert.ok(records.every(({ context }) => context.matchCount === 0));
});


test("every renderer patch label has anchors covered by the unchanged asset prefilter", async () => {
  const source = await readFile(new URL("../backend/src/renderer_asset_patch.js", import.meta.url), "utf8");
  const readTable = (name) => JSON.parse(source.split(`/*codey-renderer-patch-${name}*/`)[1]
    .split(`/*end-codey-renderer-patch-${name}*/`)[0]);
  const items = readTable("items");
  const anchors = readTable("anchors");
  const labels = [...source.split("const patchCodexRendererAsset =")[1].split("const patchCodexRendererCssAsset =")[0].matchAll(/^\s*"([^"\n]+)",\n(?:\s*true,\n)?\s*\);/gm)]
    .map((match) => match[1]);
  labels.push("stylesheet open state", "stylesheet active modal", "stylesheet browser hover", "stylesheet menu group");
  assert.match(source, /const patchCodexRendererCssAsset =/);
  assert.deepEqual([...new Set(items.map((item) => item.label))].sort(), [...new Set(labels)].sort());
  assert.equal(new Set(items.map((item) => item.label)).size, items.length);
  for (const item of items) {
    assert.ok(item.alternatives.length > 0, item.label);
    for (const alternative of item.alternatives) {
      assert.ok(alternative.every((literal) => typeof literal === "string" && literal.length), item.label);
      assert.ok(alternative.some((literal) => anchors.includes(literal)), item.label);
    }
  }
  for (const anchor of anchors) {
    assert.ok(items.some((item) => item.alternatives.some((alt) => alt.includes(anchor))), anchor);
  }
});
