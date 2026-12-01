import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { loadTypeScriptModule } from "./helpers/load-typescript-module.mjs";

test("settings reports startup health without a main-process injection mode", async () => {
  const [
    sectionsSource,
    typesSource,
    commandsSource,
    launcherRootSource,
    launcherProcessSource,
    runtimeStatusPresentation,
  ] = await Promise.all([
    readFile(new URL("../src/OperationsPanel.tsx", import.meta.url), "utf8"),
    readFile(new URL("../src/App.types.ts", import.meta.url), "utf8"),
    readFile(new URL("../backend/src/commands/runtime.rs", import.meta.url), "utf8"),
    readFile(new URL("../backend/src/launcher.rs", import.meta.url), "utf8"),
    readFile(
      new URL("../backend/src/launcher/process.rs", import.meta.url),
      "utf8",
    ),
    loadTypeScriptModule(
      new URL("../src/runtimeStatusPresentation.ts", import.meta.url),
    ),
  ]);
  const launcherSource = `${launcherRootSource}\n${launcherProcessSource}`;

  assert.match(commandsSource, /"clientPlatform": current_update_platform\(\)/);
  assert.doesNotMatch(commandsSource, /injection_statuses_for_display/);
  assert.match(typesSource, /clientPlatform\?: string/);
  assert.match(
    sectionsSource,
    /const performanceError = maintenance\?\.performanceStatus === "error"/,
  );
  assert.match(
    sectionsSource,
    /const startupNeedsAttention = maintenance\?\.performanceStatus === "degraded"/,
  );
  assert.match(sectionsSource, /startupNeedsAttention\s*\? "需检查"\s*: "正常"/);
  assert.doesNotMatch(sectionsSource, /title: "主进程注入"/);
  assert.doesNotMatch(sectionsSource, /主进程注入|injection-mode-title/);
  assert.doesNotMatch(sectionsSource, /startupInjectionMode/);
  assert.doesNotMatch(typesSource, /startupInjectionMode/);
  assert.doesNotMatch(sectionsSource, /兼容模式|主进程增强|已优化/);
  const failedSummary = runtimeStatusPresentation.summarizeInjectionScripts([
    {
      id: "windows-internal-failure",
      name: "Windows 内部保护",
      source: "builtin",
      visibility: "internal",
      status: "failed",
    },
  ]);
  assert.equal(failedSummary.internalInjectionError, true);
  assert.equal(failedSummary.failedInjectionScriptCount, 0);
  assert.doesNotMatch(sectionsSource, /injection-script-state/);
  assert.doesNotMatch(sectionsSource, /id: "opt-patch"/);
  assert.doesNotMatch(launcherSource, /fn mark_pet_slim_startup_failure/);
  assert.doesNotMatch(launcherSource, /pet_status\.status = "failed"/);
});

test("console drops diagnostic storage protection and keeps the pet setting", async () => {
  const [appSource, sectionsSource, apiSource, typesSource] = await Promise.all([
    readFile(new URL("../src/App.tsx", import.meta.url), "utf8"),
    readFile(new URL("../src/FeaturePolicyCard.tsx", import.meta.url), "utf8"),
    readFile(new URL("../src/api.ts", import.meta.url), "utf8"),
    readFile(new URL("../src/App.types.ts", import.meta.url), "utf8"),
  ]);
  const uiSource = `${appSource}\n${sectionsSource}\n${typesSource}`;

  assert.doesNotMatch(uiSource, /disableTraceLogWrites|protectCrashpadPending/);
  assert.doesNotMatch(uiSource, /TraceLogModule|traceLogStats|crashpadPendingStats/);
  assert.doesNotMatch(apiSource, /diagnostic_storage|trace_log/);
  assert.match(uiSource, /slimCodexPet/);
});
