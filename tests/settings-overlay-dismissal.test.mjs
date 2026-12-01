import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { loadTypeScriptModule } from "./helpers/load-typescript-module.mjs";

const root = new URL("../", import.meta.url);

test("settings modal keeps dismissal and stacking inside the overlay", async () => {
  const [appSource, shellSource, overlaySource, stylesSource, constants] = await Promise.all([
    readFile(new URL("src/App.tsx", root), "utf8"),
    readFile(new URL("src/SettingsModalShell.tsx", root), "utf8"),
    readFile(new URL("src/overlay.tsx", root), "utf8"),
    readFile(new URL("src/styles.css", root), "utf8"),
    loadTypeScriptModule(new URL("../src/overlay.constants.ts", import.meta.url)),
  ]);

  assert.match(
    appSource,
    /function discardSettings\(close = true\) \{[\s\S]*setConfig\(persistedConfigRef\.current\)[\s\S]*setDirty\(false\)[\s\S]*if \(close\) onClose\?\.\(\)/,
  );
  // 「放弃更改」：只在有未保存更改时出现，确认后沿用同一套恢复逻辑，控制台保持打开。
  assert.match(
    appSource,
    /function askDiscardChanges\(\) \{\s*if \(isBusy \|\| !dirty\) return;\s*setConfirmation\(\{[\s\S]*?title: "放弃未保存的更改？"[\s\S]*?confirmLabel: "放弃更改",\s*run: \(\) => discardSettings\(false\),/,
  );
  // 浮动保存条的「放弃」仍经过确认对话框。
  assert.match(appSource, /const handleDiscardChanges = useStableEvent\(askDiscardChanges\);/);
  assert.match(appSource, /const saveBar = \(dirty \|\| saving\) && \(\s*<div className="settings-save-bar"[\s\S]*?<Button disabled=\{isBusy\} onPress=\{handleDiscardChanges\}[\s\S]*?放弃/);
  assert.match(appSource, /confirmLabel: "放弃更改并关闭",\s*run: \(\) => discardSettings\(\),/, "关闭时的放弃仍会关闭控制台");
  assert.doesNotMatch(appSource, /问题反馈群|feedback-qr|FEEDBACK_GROUP_QR/);
  assert.doesNotMatch(stylesSource, /feedback-qr|config-header-feedback/);
  assert.match(appSource, /function closeSettings\(\) \{\s*if \(isBusy\) return;/);
  assert.match(
    appSource,
    /aria-label="关闭配置"[\s\S]{0,180}disabled=\{isBusy\}[\s\S]{0,100}onPress=\{handleCloseSettings\}/,
  );
  assert.match(
    shellSource,
    /<Modal\.Backdrop[\s\S]*isDismissable=\{false\}[\s\S]*isKeyboardDismissDisabled[\s\S]*onOpenChange=\{/,
  );
  assert.match(shellSource, /if \(!open\) onCancel\(\)/);
  assert.match(shellSource, /data-codey-settings-shell="true"/);
  assert.doesNotMatch(
    shellSource,
    /overlay:\s*"bg-black\/25|backdrop-blur|overlayProps=/,
  );
  assert.match(shellSource, /settings-modal-shell[\s\S]*overflow-hidden/);
  assert.doesNotMatch(shellSource, /from "@mantine\/core"/);
  assert.doesNotMatch(shellSource, /closeOnClickOutside|closeOnEscape|lockScroll=/);
  assert.doesNotMatch(overlaySource, /addEventListener\("wheel"/);
  assert.match(
    stylesSource,
    /\.page-scroll\s*\{[\s\S]*overflow-y:\s*auto;[\s\S]*overscroll-behavior:\s*contain;/,
  );
  assert.match(appSource, /onCancel=\{handleCloseSettings\}/);
  assert.doesNotMatch(overlaySource, /codey-overlay-(?:backdrop|dialog)/);
  assert.doesNotMatch(overlaySource, /REQUEST_LOG_TOKEN_KEY|hashToken/);
  assert.match(overlaySource, /toggle: \(\) => \(visible \? close\(\) : open\(\)\)/);
  assert.equal(
    overlaySource.match(/getOverlayMountTarget\(\)\.appendChild\(host\)/g)?.length,
    1,
  );
  assert.match(
    overlaySource,
    /const hide = \(\) => \{[\s\S]*if \(visible\) return;[\s\S]*host\.style\.display = "none";[\s\S]*host\.remove\(\);/,
  );
  assert.match(
    overlaySource,
    /const open = \(\) => \{[\s\S]*getOverlayMountTarget\(\)\.appendChild\(host\);/,
  );
  assert.equal(constants.SETTINGS_OVERLAY_Z_INDEX, 2_147_483_647);
  assert.equal(constants.SETTINGS_OVERLAY_Z_INDEX_CSS, "2147483647");
});

test("settings allow draft edits during saving and preserve operation and portal boundaries", async () => {
  const [appSource, featurePolicySource, promptSource, channelCardSource, channelDialogSource] =
    await Promise.all([
      readFile(new URL("src/App.tsx", root), "utf8"),
      readFile(new URL("src/FeaturePolicyCard.tsx", root), "utf8"),
      readFile(new URL("src/PromptOptimizationCard.tsx", root), "utf8"),
      readFile(new URL("src/notifications/NotificationChannelsCard.tsx", root), "utf8"),
      readFile(new URL("src/notifications/NotificationChannelDialog.tsx", root), "utf8"),
    ]);

  assert.match(appSource, /configEditingDisabled=\{isBusy && busy !== "save"\}/);
  assert.match(featurePolicySource, /className="gpu-mode-fieldset"\s*disabled=\{configEditingDisabled\}/);
  for (const setting of [
    "slimCodexPet",
    "scopeGuard",
    "hideFullAccessWarning",
    "quotaUnlockEnabled",
  ]) {
    assert.match(
      featurePolicySource,
      new RegExp(`checked=\\{config\\.${setting}\\}[\\s\\S]{0,80}disabled=\\{configEditingDisabled\\}`),
    );
  }
  assert.match(appSource, /const popupContainer = modalContainer \?\? null/);
  assert.match(
    channelCardSource,
    /<NotificationChannelDialog[\s\S]*popupContainer=\{popupContainer\}/,
  );
  for (const source of [featurePolicySource, promptSource]) {
    assert.match(source, /getPopupContainer=\{\(\) => popupContainer \?\? document\.body\}/);
  }
  assert.match(
    channelDialogSource,
    /<DialogContent[\s\S]*container=\{container \?\? popupContainer/,
  );
  assert.doesNotMatch(channelDialogSource, /from "\.\.\/components\/mantine"/);
  assert.doesNotMatch(channelDialogSource, /getPopupContainer/);
});
