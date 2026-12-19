import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import vm from "node:vm";

const patchSource = await readFile(
  new URL("../backend/src/renderer_asset_patch.js", import.meta.url),
  "utf8",
);
const assetUrl = "app://-/assets/app-primary-memory-test.js";
const accessFixture = await readFile(
  new URL("./fixtures/codex-service-tier-shared.js", import.meta.url), "utf8",
);

function loadPatch() {
  const maps = [];
  const logs = [];
  class TrackingMap extends Map {
    constructor(...args) {
      super(...args);
      maps.push(this);
    }
  }
  const context = vm.createContext({
    URL,
    Symbol,
    Map: TrackingMap,
    __codeyPatchLog: (record) => logs.push(JSON.parse(record)),
    console: { error() {} },
  });
  vm.runInContext(patchSource, context);
  return {
    logs,
    maps,
    patch(source, url = assetUrl) {
      return context.__codeyRendererPatchEntry(url, source) ?? source;
    },
  };
}

test("large rewritten assets are not retained in the patch script maps", () => {
  const harness = loadPatch();
  const bodyMiB = 4;
  const filler = "x".repeat(bodyMiB * 1024 * 1024);
  const results = [];
  for (let version = 0; version < 4; version += 1) {
    const source = `${accessFixture}const version=${version};const filler=${JSON.stringify(filler)};`;
    const patched = harness.patch(source);
    assert.notEqual(patched, source);
    assert.match(patched, /if\(null==t\)return!0/);
    results.push(patched);
  }

  assert.equal(harness.patch(results[0]), results[0]);
  assert.ok(harness.maps.length > 0);
  for (const map of harness.maps) {
    for (const value of map.values()) {
      assert.ok(
        typeof value !== "string" || value.length < 4096,
        "asset bodies must not be retained in a patch script map",
      );
    }
  }
  assert.deepEqual(harness.logs, []);
});

test("failed gate deduplication is isolated by asset URL and source length and repeated patches stay identical", () => {
  const harness = loadPatch();
  const incompatible = "supportsIndependentSpeedModes ultrafast_mode";
  assert.equal(harness.patch(incompatible), incompatible);
  assert.equal(harness.patch(incompatible), incompatible);
  assert.deepEqual(
    harness.logs.map(({ operation }) => operation),
    ["renderer_patch:service tier access"],
  );

  const changedSource = `${incompatible}\nconst changed=!0;`;
  assert.equal(harness.patch(changedSource), changedSource);
  assert.deepEqual(
    harness.logs.map(({ operation }) => operation),
    [
      "renderer_patch:service tier access",
      "renderer_patch:service tier access",
    ],
  );

  const otherUrl = "app://-/assets/app-primary-other.js";
  assert.equal(harness.patch(incompatible, otherUrl), incompatible);
  assert.equal(harness.logs.length, 3);

  const first = harness.patch(accessFixture);
  const second = harness.patch(accessFixture);
  assert.equal(first, second);
  assert.match(first, /if\(null==t\)return!0/);
  assert.equal(harness.logs.length, 3);
});

test("CDP distinguishes deduplicated failures from clean patches without hashing clean assets", async () => {
  const service = await readFile(new URL("../backend/src/renderer_asset_patch.rs", import.meta.url), "utf8");
  const [, call] = service.match(/const PATCH_CALL_FUNCTION: &str = r#"([\s\S]*?)"#;/);
  let multiplications = 0;
  const math = Object.create(Math);
  math.imul = (a, b) => { multiplications++; return Math.imul(a, b); };
  const previous = () => assert.fail("CDP should collect patch errors in the response");
  const context = vm.createContext({ URL, Math: math, __codeyPatchLog: previous, console: { error() {} } });
  const evaluate = vm.runInContext(`${patchSource}\n(${call})`, context);
  const clean = evaluate(assetUrl, accessFixture);
  assert.equal(clean.installed, true);
  assert.equal(clean.cachedFailures, 0);
  assert.equal(clean.logs.length, 0);
  assert.equal(multiplications, 0);
  const broken = accessFixture + '// locale_source enable_i18n 72216192 .localeOverride';
  const first = evaluate(assetUrl, broken);
  assert.equal(first.logs.length, 1);
  assert.equal(first.cachedFailures, 0);
  assert.ok(multiplications > 0);
  const repeated = evaluate(assetUrl, broken);
  assert.match(repeated.patched, /return!0/);
  assert.equal(repeated.patched, first.patched);
  assert.equal(repeated.logs.length, 0);
  assert.equal(repeated.cachedFailures, 1);
  assert.equal(context.__codeyPatchLog, previous);
  const repaired = evaluate(assetUrl, accessFixture);
  assert.equal(repaired.cachedFailures, 0);
  assert.equal(repaired.patched, clean.patched);
});
