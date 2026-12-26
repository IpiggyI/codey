import assert from "node:assert/strict";
import test from "node:test";

import { loadTypeScriptModule } from "./helpers/load-typescript-module.mjs";

test("dragging a model inserts it at the target and preserves intervening order", async () => {
  const { moveModelId } = await loadModelIdHelpers();
  const models = ["a", "b", "c", "d"];
  assert.deepEqual(moveModelId(models, "a", "d"), ["b", "c", "d", "a"]);
  assert.deepEqual(moveModelId(models, "d", "b"), ["a", "d", "b", "c"]);
  assert.deepEqual(moveModelId(models, " A ", "C"), ["b", "c", "a", "d"]);
  assert.deepEqual(moveModelId(models, "missing", "a"), models);
  assert.deepEqual(moveModelId(models, "a", "a"), models);
  assert.deepEqual(models, ["a", "b", "c", "d"]);
});

async function loadModelIdHelpers() {
  return loadTypeScriptModule(
    new URL("../src/modelIds.ts", import.meta.url),
  );
}

test("model IDs compare case-insensitively while preserving first spelling", async () => {
  const {
    includesModelId,
    modelIdsEqual,
    modelKey,
    partitionModelIdsByKey,
    uniqueModelIds,
    withoutModelId,
  } = await loadModelIdHelpers();

  assert.equal(modelKey(" Provider-Coder "), "provider-coder");
  assert.equal(modelIdsEqual("Provider-Coder", " provider-coder "), true);
  assert.equal(
    includesModelId(["Provider-Coder", "Provider-Reasoner"], "PROVIDER-CODER"),
    true,
  );
  assert.deepEqual(
    uniqueModelIds([
      " Provider-Coder ",
      "provider-coder",
      "Provider-Reasoner",
      "",
    ]),
    ["Provider-Coder", "Provider-Reasoner"],
  );
  assert.deepEqual(
    withoutModelId(
      ["Provider-Coder", "Provider-Reasoner", "provider-coder"],
      " PROVIDER-CODER ",
    ),
    ["Provider-Reasoner"],
  );
  assert.deepEqual(
    partitionModelIdsByKey(
      ["Provider-Coder", "other-model", "PROVIDER-REASONER"],
      new Set(["provider-coder", "provider-reasoner"]),
    ),
    {
      matching: ["Provider-Coder", "PROVIDER-REASONER"],
      remaining: ["other-model"],
    },
  );
});

test("model keys fold only ASCII case and settings ignore inherited properties", async () => {
  const { modelKey, modelSetting } = await loadModelIdHelpers();
  assert.equal(modelKey(" Model-\u212A "), "model-\u212A");
  assert.equal(modelKey("ÄBC"), "Äbc");
  assert.equal(modelSetting({}, "constructor"), undefined);
  assert.equal(modelSetting(undefined, "a"), undefined);
  assert.deepEqual(modelSetting({ constructor: ["a"] }, "constructor"), ["a"]);
});
