// Codex 渲染进程资产源补丁。原本是主进程 protocol.handle 里对 app:// 响应
// 做改写的纯函数部分；Electron fuse 关闭后主进程注入不可用，改由浏览器级补丁
// 服务在 Fetch 响应暂停时调用纯函数入口，结果按资产文件名缓存在 Codey 侧。
// 本文件只依赖页面 JS 环境，不使用任何 Node/Electron API。
(() => {
  const rendererPatchOptions =
    typeof globalThis.__CODEY_RENDERER_PATCH_OPTIONS__ === "object" &&
    globalThis.__CODEY_RENDERER_PATCH_OPTIONS__ !== null
      ? globalThis.__CODEY_RENDERER_PATCH_OPTIONS__
      : {};
  const disablePet = rendererPatchOptions.disablePet === true;
  const threadOwnerDiscoveryTimeoutMs = 150;
  // 补丁失败由求值表达式收集，经返回值交给 Rust 记录。
  const recordCodeyPatchFailure = (operation, error, context = {}) => {
    try {
      const message = error instanceof Error
        ? `${error.name}: ${error.message}${error.stack ? `\n${error.stack}` : ""}`
        : String(error || "unknown patch failure");
      const record = JSON.stringify({ operation, message, context });
      const reporter = globalThis.__codeyPatchLog;
      if (typeof reporter === "function") {
        reporter(record);
      } else {
        console.error("[Codey]", record);
      }
    } catch {}
  };
  const maxRendererPatchFailureKeys = 64;
  const rendererPatchFailuresByUrl = new Map();
  const rendererPatchSourceFingerprint = (source) => {
    // 同一地址的新包可能长度不变，只有源码指纹相同才复用失配记录。
    let hash = 2166136261;
    for (let index = 0; index < source.length; index += 1) {
      hash ^= source.charCodeAt(index);
      hash = Math.imul(hash, 16777619);
    }
    return `${source.length}:${hash >>> 0}`;
  };
  let activeRendererPatchFailures = null;
  // 各渲染器门控相互独立。压缩代码的锚点可能随版本或平台变化；
  // 单个门控失配时记录错误并跳过，继续应用其余门控。
  // 日志附带相邻锚点的可打印源码片段，便于适配现场资源。
  // 只截取传入的静态资产源码，不读取输入框、会话状态或凭据。
  // 模型补丁优先记录过滤函数，避免被同一资产里更早的 Fast 控件占满。
  const rendererModelFilterDiagnosticAnchor =
    /function\s+[$A-Z_a-z][$\w]*\(\{[^}]{0,1024}\bisCustomModelProvider\s*:[^}]{0,256}\bmodel\s*:[^}]{0,256}\buseHiddenModels\s*:[^}]{0,256}\}\)\s*\{/;
  const rendererModelGateDiagnosticAnchors = {
    "model allowlist": [
      rendererModelFilterDiagnosticAnchor,
      /[$A-Z_a-z][$\w]*\.has\(\s*[$A-Z_a-z][$\w]*\.model\s*\)/,
      "useHiddenModels:",
      "availableModels:",
      "isCustomModelProvider:",
    ],
    "model visibility": [
      rendererModelFilterDiagnosticAnchor,
      "amazonBedrock",
      /[$A-Z_a-z][$\w]*\.hidden\b/,
      "useHiddenModels:",
      "isCustomModelProvider:",
    ],
  };
  const rendererGateDiagnosticAnchors = [
    "`composer.toggleFastMode`",
    "composer.speedSlashCommand.disableDescription",
    "selectedServiceTier",
    "featureRequirements?.fast_mode",
    "useHiddenModels",
    "availableOptions.length",
    "includeUltraReasoningEffort",
    "serviceTierAccess:",
    "supportsIndependentSpeedModes",
    "getHasInProgressLocalConversation",
    "electron-app-state-snapshot-request",
    "isCustomModelProvider",
    "orbit.navigation",
    "durationThreshold:16",
    "EventLoopBlockRenderer",
    "tokenizeTimeLimit:0",
    "review.fileSource.breadcrumb.ariaLabel",
    "\"custom-avatars\"",
    "codex.localEnvironmentConfigPath",
    "chatgpt-work-flat-project-sidebar-mode-v2",
    "bluetooth_signal_ready",
    "isComputerUseGateEnabled:",
    "electron-desktop-features-changed",
    ".setFeatures({",
    "model/list",
    "operationSource:\"turn_diff_analytics\"",
    "removeConversationBrowserStateIfEmpty(",
    "request-user-input-auto-resolution-changed",
  ];
  const rendererGateFailureExcerpts = (source, name) => {
    const excerpts = [];
    const ranges = [];
    const anchors = rendererModelGateDiagnosticAnchors[name] ?? [
      ...(rendererPatchItems.find((item) => item.label === name)?.alternatives.flat() ?? []),
      ...rendererGateDiagnosticAnchors,
    ];
    for (const anchor of anchors) {
      if (excerpts.length >= 2) break;
      const index = typeof anchor === "string"
        ? source.indexOf(anchor)
        : source.search(anchor);
      if (index < 0) continue;
      if (ranges.some(([start, end]) => index >= start && index < end)) continue;
      const start = Math.max(0, index - 120);
      const end = Math.min(source.length, start + 640);
      ranges.push([start, end]);
      excerpts.push(
        source
          .slice(start, end)
          .replace(/[^\x20-\x7E]/g, "?"),
      );
    }
    return excerpts;
  };
  const recordIncompatibleRendererGate = (source, name, matchCount) => {
    activeRendererPatchFailures?.add(name);
    const message =
      `Codey skipped an incompatible Codex renderer patch: ${name} gate matched ${matchCount} times`;
    const context = { matchCount };
    const excerpts = rendererGateFailureExcerpts(source, name);
    if (excerpts.length) context.excerpts = excerpts;
    recordCodeyPatchFailure(`renderer_patch:${name}`, message, context);
    try {
      console.error(message);
    } catch {}
    return source;
  };
  const replaceUniqueRendererGate = (source, pattern, replacement, name, legacy = false) => {
    // 页面重载或恢复会再次请求同一资产。已确认失配的门控直接跳过，
    // 避免重复扫描整份源码和记录相同错误。
    if (activeRendererPatchFailures?.has(name)) return source;
    const gates = Array.isArray(pattern) ? pattern : [{ pattern, replacement }];
    let matchCount = 0;
    let patched = source;
    for (const gate of gates) {
      let gateCount = 0;
      const candidate = source.replace(gate.pattern, (...args) => {
        gateCount += 1;
        return typeof gate.replacement === "function"
          ? gate.replacement(...args)
          : gate.replacement;
      });
      if (gateCount > 0 && matchCount === 0) patched = candidate;
      matchCount += gateCount;
    }
    if (legacy && matchCount === 0) return source;
    if (matchCount !== 1) {
      return recordIncompatibleRendererGate(source, name, matchCount);
    }
    return patched;
  };
  const replaceMarkedRendererGate = (source, pattern, replacement, name) => {
    const marker = `/*codey:${name}*/`;
    if (source.includes(marker)) return source;
    const patched = replaceUniqueRendererGate(source, pattern, replacement, name);
    return patched === source ? source : `${patched}\n${marker}`;
  };
  const rendererHasNativeCustomProviderModelAccess = (source) =>
    /function\s+[$A-Z_a-z][$\w]*\(\{[^}]*isCustomModelProvider\s*:\s*([$A-Z_a-z][$\w]*)[^}]*model\s*:\s*([$A-Z_a-z][$\w]*)[^}]*useHiddenModels\s*:\s*([$A-Z_a-z][$\w]*)[^}]*\}\)\s*\{\s*return[\s\S]{0,512}?\3\s*&&\s*!\s*\1\s*&&[\s\S]{0,256}?\?\s*[$A-Z_a-z][$\w]*\.has\(\s*\2\.model\s*\)\s*:\s*!\s*\2\.hidden\s*\)*\s*\}/.test(
      source,
    ) ||
    // 新版增加访问计划判断，仍由自定义提供方标记绕过账号白名单。
    /function\s+[$A-Z_a-z][$\w]*\(\{additionalAvailableModels:([$A-Z_a-z][$\w]*),apiKeyDaybreakSupported:([$A-Z_a-z][$\w]*),authMethod:([$A-Z_a-z][$\w]*),availableModels:([$A-Z_a-z][$\w]*),hasConfiguredModelCatalog:([$A-Z_a-z][$\w]*),isCustomModelProvider:([$A-Z_a-z][$\w]*),model:([$A-Z_a-z][$\w]*),useHiddenModels:([$A-Z_a-z][$\w]*)\}\)\{let ([$A-Z_a-z][$\w]*)=\7\.availableAccessPrograms\?\.cyber;return \3===`apikey`&&!\2&&\9!=null&&\9\.length>0&&!\9\.includes\(`standard`\)\?!1:\1\?\.has\(\7\.model\)===!0\|\|\7\.model!==`codex-auto-review`&&\(\5&&!\7\.hidden\|\|\(\8&&!\6&&\3!==`amazonBedrock`\?\4\.has\(\7\.model\)\|\|\3===`apikey`&&\2&&!\7\.hidden&&\9\?\.some\(([$A-Z_a-z][$\w]*)=>\10!==`standard`\)===!0:!\7\.hidden\)\)\}/.test(
      source,
    );
  const replacePetRendererImportWithStubs = (match, importClause) => {
    if (typeof importClause !== "string" || importClause.trim() === "") {
      return "";
    }
    const localBindings = [];
    const rememberBinding = (binding) => {
      if (
        /^[$A-Z_a-z][$\w]*$/.test(binding)
        && !localBindings.includes(binding)
      ) {
        localBindings.push(binding);
      }
    };
    const defaultBinding = importClause.match(/^\s*([$A-Z_a-z][$\w]*)/);
    if (defaultBinding) rememberBinding(defaultBinding[1]);
    for (const specifier of importClause.matchAll(
      /(?:^|[,{])\s*([$A-Z_a-z][$\w]*)(?:\s+as\s+([$A-Z_a-z][$\w]*))?\s*(?=[,}])/g,
    )) {
      rememberBinding(specifier[2] ?? specifier[1]);
    }
    for (const namespace of importClause.matchAll(
      /\*\s+as\s+([$A-Z_a-z][$\w]*)/g,
    )) {
      rememberBinding(namespace[1]);
    }
    if (!localBindings.length) {
      const message =
        "Codey could not identify Codex pet settings renderer import bindings";
      recordCodeyPatchFailure("renderer_patch:pet settings avatar resources", message);
      try {
        console.error(message);
      } catch {}
      return match;
    }
    const [firstBinding, ...aliases] = localBindings;
    const aliasDeclarations = aliases
      .map((binding) => `,${binding}=${firstBinding}`)
      .join("");
    return `const ${firstBinding}=(()=>{const target=function(){return null};return new Proxy(target,{get(target,property,receiver){if(property===Symbol.iterator)return function*(){};if(property===\`map\`||property===\`filter\`||property===\`flatMap\`||property===\`slice\`)return()=>[];if(property===\`then\`)return void 0;return Reflect.get(target,property,receiver)},construct(){return{}}})})()${aliasDeclarations};`;
  };
  // 旧版设置页只导入 codex-avatar；新版把预览拆到按钮、宠物资源表和
  // 头像选项钩子。设置页可能同时导入多份资源，因此替换所有匹配项。
  const petRendererResourceImport =
    /import(?:\s*([^;"']+?)\s*from)?\s*["']\.\/(?:codex-avatar|codex-pet-assets|avatar-mascot-button|use-avatar-options)(?:[~-][^/"']*)?\.js["']/;
  const petRendererResourceImportAll = new RegExp(
    petRendererResourceImport.source,
    "g",
  );
  const replacePetRendererResourceImports = (source, name) => {
    if (activeRendererPatchFailures?.has(name)) return source;
    let count = 0;
    const patched = source.replace(petRendererResourceImportAll, (...args) => {
      count += 1;
      return replacePetRendererImportWithStubs(...args);
    });
    if (count === 0) return recordIncompatibleRendererGate(source, name, count);
    return patched;
  };
  const threadOwnerDiscoveryExpression = (
    coordinationName,
    hostIdName,
    conversationIdName,
  ) =>
    [
      "await (globalThis.__CODEY_THREAD_OWNER_DISCOVERY_V2__??=(()=>{",
      "const requestsByClient=new WeakMap;",
      "return{find(client,hostId,conversationId){",
      "let requests=requestsByClient.get(client);",
      "if(requests==null){requests=new Map;requestsByClient.set(client,requests)}",
      "const key=String(hostId)+String.fromCharCode(0)+String(conversationId);",
      "const existing=requests.get(key);",
      "if(existing!=null)return existing;",
      "let settled=false,timer;",
      "const lookup=Promise.resolve().then(()=>client.findThreadOwner({hostId,conversationId}));",
      "const request=new Promise((resolve,reject)=>{",
      `timer=globalThis.setTimeout(()=>{if(settled)return;settled=true;resolve(null)},${threadOwnerDiscoveryTimeoutMs});`,
      "lookup.then(owner=>{",
      "if(settled)return;",
      "settled=true;globalThis.clearTimeout(timer);",
      "resolve(owner)",
      "},error=>{",
      "if(settled)return;",
      "settled=true;globalThis.clearTimeout(timer);reject(error)",
      "})",
      "}).finally(()=>{if(requests.get(key)===request)requests.delete(key)});",
      "requests.set(key,request);",
      "return request",
      "}}",
      "})()).find(",
      `${coordinationName}.clientCoordination,${hostIdName},${conversationIdName})`,
    ].join("");
  // 每项改写的前置字面量。资源一个都不含时整段跳过；Codey 后端读取同一份
  // 列表，在把资源送进页面求值前预筛。新增改写必须登记它依赖的字面量。
  // 逐项前置字面量：任一组完整出现即适用；legacy 只豁免新版数字构建的缺失。
  const rendererPatchItems = /*codey-renderer-patch-items*/[
    {"label": "app server manager registry", "alternatives": [["inactiveThreadUnsubscriber.clearConversationStreamOwnership", "getStreamRole(", "updateConversationState("], ["inactiveThreadUnsubscriber.clearConversationStreamOwnership", "hasLocalHistorySubscription(", "updateConversationState("]]},
    {"label": "model route bridge preflight", "alternatives": [["codex-message-from-view", "sendMessageFromView", "Failed to send message from view"]]},
    {"label": "app server request route preflight", "alternatives": [["AppServerRequestClient is missing a message dispatcher", "mcp_request_enqueued"]]},
    {"label": "app server request identity tracking", "alternatives": [["AppServerRequestClient is missing a message dispatcher", "mcp_request_enqueued"]]},
    {"label": "app server model result rewrite", "alternatives": [["AppServerRequestClient is missing a message dispatcher", "mcp_request_enqueued"]]},
    {"label": "pet settings avatar resources", "alternatives": [["settings.", "import", "codex-avatar"], ["settings.", "import", "codex-pet-assets"], ["settings.", "import", "avatar-mascot-button"], ["settings.", "import", "use-avatar-options"]], "legacy": "旧版 Vite 设置页的静态导入；Rspack 已使用数字模块。", "disablePet": true},
    {"label": "avatar overlay prewarm", "alternatives": [["shouldPrewarmAvatarOverlay:", "electron-avatar-overlay-restore-ready"]], "legacy": "Codex 26.1120 起页面不再请求预热隐藏头像浮窗，只在仍发送该字段的版本上改写。", "disablePet": true},
    {"label": "pricing webview prewarm", "alternatives": [["forcePricingRefreshInBackground", "use_embedded_checkout"], ["isPrewarm:", "use_embedded_checkout", "use_embedded_credit_checkout"]]},
    {"label": "credit checkout webview prewarm", "alternatives": [["isPrewarm:", "use_embedded_credit_checkout"]]},
    {"label": "hosted app server manager marker", "alternatives": [["Desktop host did not provide its AppServerManager service"]]},
    {"label": "default Chinese locale", "alternatives": [["72216192", "enable_i18n", "locale_source", ".localeOverride"]]},
    {"label": "thread owner discovery coalescing", "alternatives": [["maybe_resume_owner_discovery_failed", "followExistingOwner", ".clientCoordination.findThreadOwner"]], "legacy": "旧版页面内所有者发现入口；26.1029 数字资源中已无这些前置字面量。"},
    {"label": "completed thread reconciliation", "alternatives": [["getHasInProgressLocalConversation(", "inactiveThreadUnsubscriber.clearConversationStreamOwnership", "getConversationStreamRevision("], ["getHasInProgressLocalConversation(", "inactiveThreadUnsubscriber.clearConversationStreamOwnership", "hasLocalHistorySubscription(", "getThreadExecutionState("], ["inactiveThreadUnsubscriber.clearConversationStreamOwnership", "hasLocalHistorySubscription(", "getThreadExecutionState(", "inProgress:", "activeTurnId:"]]},
    {"label": "model allowlist", "alternatives": [["\"amazonBedrock\"!==", "availableAccessPrograms?.cyber", "useHiddenModels:"], ["useHiddenModels:", "availableModels:", "includeUltraReasoningEffort", "amazonBedrock"]], "legacy": "新版直接采用模型可见性，不再按账号白名单过滤普通模型。"},
    {"label": "model visibility", "alternatives": [["\"amazonBedrock\"!==", "availableAccessPrograms?.cyber", "useHiddenModels:"], ["useHiddenModels:", "includeUltraReasoningEffort", "amazonBedrock"]], "legacy": "新版直接读取模型的 hidden 字段。"},
    {"label": "third-party Ultra reasoning", "alternatives": [["includeUltraReasoningEffort:", "isCustomModelProvider:", "modelCatalogPath:", "1186680773"], ["includeUltraReasoningEffort:", "isCustomModelProvider:", "teamCatalog:", "1186680773"], ["includeUltraReasoningEffort:", "teamCatalog:", "1186680773", "model_catalog_json"]]},
    {"label": "service tier access", "alternatives": [["supportsIndependentSpeedModes", "ultrafast_mode"]]},
    {"label": "service tier access state", "alternatives": [["serviceTierAccess:", "isLoading:"]]},
    {"label": "service tier request model validation", "alternatives": [["Failed to read service tier for request"]]},
    {"label": "fast model trigger availability", "alternatives": [["composer.intelligenceDropdown.model.title", "modelPickerTriggerConfig:", "selectedServiceTierIconKind:"], ["composer.intelligenceDropdown.tooltip", "modelPickerTriggerConfig:", "selectedServiceTierIconKind:"]]},
    {"label": "fast model trigger fallback", "alternatives": [["composer.intelligenceDropdown.model.title", "modelPickerTriggerConfig:", "selectedServiceTierIconKind:"]], "legacy": "旧版模型入口的 Fast 标识；新版入口原生检查配置。"},
    {"label": "app state heartbeat snapshot", "alternatives": [["electron-app-state-snapshot-request"], ["collectAppStateSnapshot(", "renderer_workload_snapshot", "collectFeedbackWorkloadSummary"], ["renderer_workload_snapshot", ".collectAppStateSnapshot("]]},
    {"label": "interaction CPU sampling", "alternatives": [["activeInteractions=new Map", "beginCpuSampling"]]},
    {"label": "interaction heartbeat", "alternatives": [["activeInteractions=new Map", "beginCpuSampling"]]},
    {"label": "syntax highlight worker pool", "alternatives": [["totalASTLRUCacheSize:", "poolSize:", "workerFactory:"]]},
    {"label": "thread scroll restoration distance", "alternatives": [["threadScroll.restore", "threadScroll.initialRead", "previousViewportHeightPx:"], ["threadScroll.restore", "threadScroll.initialRead", "distanceFromBottom:", ".range-"]], "legacy": "Codex 26.1215 已按顶部、阅读锚点和保存位置分支计算距离，复用同一次测量。"},
    {"label": "thread resize viewport height", "alternatives": [["threadScroll.restore", "threadScroll.initialRead", "previousViewportHeightPx:"]], "legacy": "Codex 26.1215 缩放回调已从一次测量中解构视口高度。"},
    {"label": "thread resize pinned top", "alternatives": [["threadScroll.restore", "threadScroll.initialRead", "previousViewportHeightPx:"]], "legacy": "新版 Codex 的缩放回调自带顶部固定分支，仍改写旧版入口。"},
    {"label": "orbit character preload iframe", "alternatives": [["orbit-character-preloaded", "allow-same-origin"]]},
    {"label": "startup secondary route prefetch", "alternatives": [["general-settings", "appearance", "keyboard-shortcuts"]]},
    {"label": "sentry loaf observer", "alternatives": [["PerformanceObserver.supportedEntryTypes.includes(\"long-animation-frame\")", "auto.ui.browser.metrics"]], "legacy": "新版已移除 Sentry 的长帧归因观察者。"},
    {"label": "interaction loaf observers", "alternatives": [["ensureObserver(\"long-animation-frame\")", "ensureObserver(\"longtask\")"]]},
    {"label": "codex pages pending observation sampler", "alternatives": [["_pending_observations", "pending_age_ms", "setInterval("]]},
    {"label": "statsig post-login bootstrap timeout", "alternatives": [["Reached the post-login Statsig bootstrap deadline", "Timed out while fetching post-login Statsig bootstrap"]], "legacy": "Codex 26.1215 启动总时限与单次请求时限改为分别匹配。"},
    {"label": "statsig fallback identity non-blocking", "alternatives": [["CodexStatsigProvider.async.identity"]]},
    {"label": "statsig async client init cap", "alternatives": [["useStatsigInternalClientFactoryAsync=function(", ".initializeAsync().catch("]]},
    {"label": "personal checkout webview prewarm", "alternatives": [["checkout-webview-presentation-changed", "isPrewarm:"], [".setCheckoutPresentation(", "isPrewarm:"], ["CheckoutPersonalWebviewHost", "isPrewarm:!0"]]},
    {"label": "personal checkout prewarm element", "alternatives": [["checkout-webview-presentation-changed", "isPrewarm:"], [".setCheckoutPresentation(", "isPrewarm:"], ["CheckoutPersonalWebviewHost", "isPrewarm:!0"]]},
    {"label": "orbit navigation startup prefetch", "alternatives": [["orbit.navigation", ".prefetch()", "general-settings", "appearance", "keyboard-shortcuts"]]},
    {"label": "frame gap event observer", "alternatives": [["durationThreshold:16", "PerformanceEventTiming", "eventsSupported:"]]},
    {"label": "startup event observer", "alternatives": [["durationThreshold:16", "this.eventObserver=new PerformanceObserver"]]},
    {"label": "renderer hang detection", "alternatives": [["EventLoopBlockRenderer", "rendererHangDetectionEnabled"]]},
    {"label": "shiki tokenize time limit", "alternatives": [["tokenizeTimeLimit:0", "tokenizeMaxLineLength:", "cssVariablePrefix:"]]},
    {"label": "file breadcrumb resize observer guard", "alternatives": [["review.fileSource.breadcrumb.ariaLabel", "currentCSSZoom", "paddingInlineEnd"], ["review.fileSource.breadcrumb.ariaLabel", "currentCSSZoom", "\"--path-width\""]]},
    {"label": "custom avatars slim short-circuit", "alternatives": [["\"custom-avatars\"", ".appServices.customAvatars.load()"]], "disablePet": true},
    {"label": "paste attachment character threshold", "alternatives": [["codex.localEnvironmentConfigPath", ":()=>501,"], ["huD:()=>5e3"], ["KO:()=>5e3", "tR:()=>25e3", "I2:()=>\"wsl\""]]},
    {"label": "sidebar project groups updated_at sort", "alternatives": [["chatgpt-work-flat-project-sidebar-mode-v2", "SIDEBAR_PROJECT_THREAD_ORDERS", "manualThreadIds:"]]},
    {"label": "bluetooth dictation clock stopped fallback", "alternatives": [["bluetooth_signal_ready", "hands_free", "Microphone input ended"]]},
    {"label": "windows computer use beta requirement", "alternatives": [["isComputerUseGateEnabled:", "areRequiredFeaturesEnabled:", "windows_computer_use"]]},
    {"label": "computer use availability gate", "alternatives": [["isComputerUseGateEnabled:", "areRequiredFeaturesEnabled:", "windows_computer_use"]]},
    {"label": "desktop features sync statsig guard", "alternatives": [["electron-desktop-features-changed", "browserUseTinysky:", "nodeReplEnforceModelCheck:", "deferCuaTools:"], [".setFeatures({", "browserUseTinysky:", "nodeReplEnforceModelCheck:", "deferCuaTools:"]]},
    {"label": "desktop computer use runtime features", "alternatives": [["electron-desktop-features-changed", "browserUseTinysky:", "nodeReplEnforceModelCheck:", "deferCuaTools:"], [".setFeatures({", "browserUseTinysky:", "nodeReplEnforceModelCheck:", "deferCuaTools:"]]},
    {"label": "hosted model list query rewrite", "alternatives": [["model/list", "includeUltraReasoningEffort:", "teamCatalog:", "1186680773"]]},
    {"label": "turn diff analytics start capture", "alternatives": [["operationSource:\"turn_diff_analytics\"", "turn-diff-capture-start", "turn-diff-capture-complete", "visualizationSnapshot:"]], "legacy": "Codex 26.1215 改在遥测入口阻止采集。"},
    {"label": "turn diff analytics complete capture", "alternatives": [["operationSource:\"turn_diff_analytics\"", "turn-diff-capture-start", "turn-diff-capture-complete", "visualizationSnapshot:"]], "legacy": "Codex 26.1215 改在遥测入口阻止采集。"},
    {"label": "browser sidebar conversation disposer export", "alternatives": [["removeConversationBrowserStateIfEmpty(", "ownerRoutePathsByConversation.delete(", "browser-sidebar-destroy-webview"]]},
    {"label": "evict conversation browser sidebar cleanup", "alternatives": [["removeConversationBrowserStateIfEmpty(", "ownerRoutePathsByConversation.delete(", "evictConversation("]], "legacy": "旧版会话逐出入口；新版通过侧栏清理入口销毁标签。"},
    {"label": "desktop appServices reference for input snooze", "alternatives": [["request-user-input-auto-resolution-changed", "request-user-input-auto-resolution-snapshot", "owlBrowserCrashCounter"]], "legacy": "Codex 26.1215 改在宿主初始化时导出服务。"},
    {"label": "user input auto resolution snooze dispatch", "alternatives": [["request-user-input-auto-resolution-changed", "request-user-input-auto-resolution-snapshot", "owlBrowserCrashCounter"]], "legacy": "Codex 26.1215 改在快照与增量共用的状态写入点暂停。"},
    {"label": "user input auto resolution state snoozed", "alternatives": [["request-user-input-auto-resolution-changed", "request-user-input-auto-resolution-snapshot", "owlBrowserCrashCounter"]], "legacy": "Codex 26.1215 改用宿主回传的实际倒计时状态。"},
    {"label": "durable host lsp configured languages skip", "alternatives": [["\"lsp-configured-languages\"", ".configuredLanguageIds(", "\"login-required\""]]},
    {"label": "in-progress null-phase worked-for guard", "alternatives": [["workedCompletedAtMs:", "finalAssistantStartedAtMs:", "\"worked-for\""]]},
    {"label": "in-progress null-phase collapse guard", "alternatives": [["{isTurnInProgress:", ".phase==null&&", ".requestUserInputAsync==null"], ["{isTurnInProgress:", ".phase&&\"async\"!==", ".requestUserInputAsync)&&"], ["{isTurnInProgress:", "assistantItem:", ".requestUserInputAsync"]]},
    {"label": "active conversation mark-read guard", "alternatives": [["chatGptConversationQueryById$", "isTranscriptVisible:", "?.dismissCurrent()"]]},
    {"label": "composer usage banner state", "alternatives": [["codex.upsellBanner.enterprise.warning.title", "onDismissImageGenerationLimit:", "canShowUsageBanners:", "lowerPriorityContent"], ["providerUsageNotice:", "imageGenerationLimit:null,onDismissImageGenerationLimit:null,rateLimit:", "canShowUsageBanners:", "lowerPriorityContent"]]},
    {"label": "composer usage banner controller", "alternatives": [["codex.upsellBanner.enterprise.warning.title", "onDismissImageGenerationLimit:", "canShowUsageBanners:", "lowerPriorityContent"], ["providerUsageNotice:", "imageGenerationLimit:null,onDismissImageGenerationLimit:null,rateLimit:", "canShowUsageBanners:", "lowerPriorityContent"]]},
    {"label": "stylesheet open state", "alternatives": [[":has([data-state=open])"], [":has(>[data-state=open])"], [":has(button[data-state=open])"], [":has(:is(button[data-state=open]))"], [":has([aria-expanded=true],[data-state=open])"]]},
    {"label": "hosted app server rpc client register", "alternatives": [["Desktop host did not provide its AppServerManager service", "directPortGeneration:", "rpc:"], ["Desktop host did not provide its AppServerManager service", "cloudThreadDeletion:", "asyncSnapshots:", "rpc:"]]},
    {"label": "hosted app server rpc client cleanup", "alternatives": [["Desktop host did not provide its AppServerManager service", ".connection=null"]]},
    {"label": "desktop appServices bootstrap export", "alternatives": [["setAppHost:function(", "setAppServices:function("]]},
    {"label": "local fork reasoning after manual compaction", "alternatives": [["sourceWorkspaceRoot:", ".getThreadExecutionState(", "reasoningEffort:", "?.latestReasoningEffort??null", "forkConversationActions."]]},
    {"label": "model settings supported reasoning clamp", "alternatives": [["isWaitingForFallback:", "catalogDefaultModel:", "catalogModels:"]]},
    {"label": "saved reasoning effort supported clamp", "alternatives": [["defaultModel?.defaultReasoningEffort??\"medium\"", "supportedReasoningEfforts?.map(", "userSavedReasoningEffort:"]]},
    {"label": "ultra full-access confirmation skip", "alternatives": [["onContinueWithFullAccess:", "onContinueWithFallback:", "selectComposerModelAndReasoningEffort:"]]},
    {"label": "thread speed comparison", "alternatives": [[".tierUnavailable(", ".serviceTiers?.find("]]},
    {"label": "large single-line file editor", "alternatives": [["\"data-pierre-editor-surface\"", "disableWorkerPool:!0", ".fileOptions,diffStyle:", "useTokenTransformer:!"]]},
    {"label": "local workspace file copy", "alternatives": [["workspace-file-copy-contents", ".getQueryData(", ".FIVE_SECONDS", ".contents)"]]},
    {"label": "statsig post-login bootstrap attempt", "alternatives": [["Timed out while fetching post-login Statsig bootstrap", ".abort("]]},
    {"label": "statsig post-login bootstrap deadline", "alternatives": [["Reached the post-login Statsig bootstrap deadline", ".abort("]]},
    {"label": "turn diff analytics eligibility", "alternatives": [[".getTurnDiffContext", "operationSource:\"turn_diff_analytics\"", "turn-diff-capture-start", "turn-diff-capture-complete", "visualizationSnapshot:"]]},
    {"label": "user input auto resolution snooze", "alternatives": [["request-user-input-auto-resolution-changed", "request-user-input-auto-resolution-snapshot", ".requestId,resolutionState:"]]},
    {"label": "virtualized turn resize observer raf", "alternatives": [["\"transcript.flushMeasuredHeights\"", "case\"latest-turn-follow-content\":", "new ResizeObserver("]]},
    {"label": "sidebar project actions label", "alternatives": [["\"sidebarElectron.workspaceOptions\"", "\"sidebarElectron.remoteProjectOptions\"", "workspaceRootLabels:"]], "legacy": "Codex 26.1215 项目操作菜单已优先采用项目自己的名称。"},
    {"label": "stylesheet active modal", "alternatives": [["[aria-modal=true]:not([data-state=closed])"]]},
    {"label": "stylesheet browser hover", "alternatives": [["[data-codex-window-type=browser]", ":hover"]]},
    {"label": "stylesheet menu group", "alternatives": [[":has(div:not([role=group]))~"]]},
    {"label": "git live query updated reset failures", "alternatives": [["\"subscribe-live-query\"", "\"git-live-query-failed\"", "\"git-live-query-updated\""]]},
    {"label": "git live query retry backoff", "alternatives": [["\"subscribe-live-query\"", "\"git-live-query-failed\"", "\"git-live-query-updated\""]]},
    {"label": "git live query failed storm guard", "alternatives": [["\"subscribe-live-query\"", "\"git-live-query-failed\"", "\"git-live-query-updated\""]]},
    {"label": "save reading paragraph", "alternatives": [["routeBookmark:{scrollTop:", "?.hasSaved()", "data-content-search-unit-key", "threadScroll.restore"]]},
    {"label": "restore reading paragraph", "alternatives": [["routeBookmark:{scrollTop:", "?.hasSaved()", "data-content-search-unit-key", "threadScroll.restore"]]}
  ]/*end-codey-renderer-patch-items*/;
  const rendererPatchAnchors = /*codey-renderer-patch-anchors*/[
    "inactiveThreadUnsubscriber.clearConversationStreamOwnership",
    "sendMessageFromView",
    "AppServerRequestClient is missing a message dispatcher",
    "codex-avatar",
    "codex-pet-assets",
    "avatar-mascot-button",
    "use-avatar-options",
    "shouldPrewarmAvatarOverlay:",
    "forcePricingRefreshInBackground",
    "use_embedded_credit_checkout",
    "Desktop host did not provide its AppServerManager service",
    "includeUltraReasoningEffort:",
    "supportsIndependentSpeedModes",
    "serviceTierAccess:",
    "electron-app-state-snapshot-request",
    "renderer_workload_snapshot",
    "activeInteractions=new Map",
    "locale_source",
    "useHiddenModels:",
    "modelPickerTriggerConfig:",
    "Failed to read service tier for request",
    "maybe_resume_owner_discovery_failed",
    "totalASTLRUCacheSize:",
    "threadScroll.restore",
    "orbit-character-preloaded",
    "general-settings",
    "PerformanceObserver.supportedEntryTypes.includes(\"long-animation-frame\")",
    "ensureObserver(\"long-animation-frame\")",
    "_pending_observations",
    "Reached the post-login Statsig bootstrap deadline",
    "CodexStatsigProvider.async.identity",
    "useStatsigInternalClientFactoryAsync=function(",
    "checkout-webview-presentation-changed",
    ".setCheckoutPresentation(",
    "orbit.navigation",
    "durationThreshold:16",
    "EventLoopBlockRenderer",
    "tokenizeTimeLimit:0",
    "review.fileSource.breadcrumb.ariaLabel",
    "\"custom-avatars\"",
    "codex.localEnvironmentConfigPath",
    "chatgpt-work-flat-project-sidebar-mode-v2",
    "bluetooth_signal_ready",
    "isComputerUseGateEnabled:",
    "electron-desktop-features-changed",
    ".setFeatures({",
    "model/list",
    "operationSource:\"turn_diff_analytics\"",
    "removeConversationBrowserStateIfEmpty(",
    "request-user-input-auto-resolution-changed",
    ":has(>[data-state=open])",
    ":has(button[data-state=open])",
    ":has([data-state=open])",
    ":has(:is(button[data-state=open]))",
    ":has([aria-expanded=true],[data-state=open])",
    "huD:()=>5e3",
    "\"lsp-configured-languages\"",
    "workedCompletedAtMs:",
    "{isTurnInProgress:",
    "chatGptConversationQueryById$",
    "codex.upsellBanner.enterprise.warning.title",
    "setAppHost:function(",
    "sourceWorkspaceRoot:",
    "isWaitingForFallback:",
    "defaultModel?.defaultReasoningEffort??\"medium\"",
    "onContinueWithFullAccess:",
    ".tierUnavailable(",
    "\"data-pierre-editor-surface\"",
    "workspace-file-copy-contents",
    "Timed out while fetching post-login Statsig bootstrap",
    "\"transcript.flushMeasuredHeights\"",
    "\"sidebarElectron.workspaceOptions\"",
    "KO:()=>5e3",
    "[aria-modal=true]:not([data-state=closed])",
    "[data-codex-window-type=browser]",
    ":has(div:not([role=group]))~",
    "\"subscribe-live-query\"",
    "providerUsageNotice:",
    "CheckoutPersonalWebviewHost"
  ]/*end-codey-renderer-patch-anchors*/;
  if (rendererPatchItems.some((item) => item.alternatives.some((literals) =>
    !literals.some((literal) => rendererPatchAnchors.includes(literal))))) {
    throw new Error("页面资源补丁逐项定义与预筛字面量不一致");
  }
  const petOnlyPatchAnchors = new Set([
    "codex-avatar",
    "codex-pet-assets",
    "avatar-mascot-button",
    "use-avatar-options",
    "shouldPrewarmAvatarOverlay:",
    '"custom-avatars"',
  ]);
  const activeRendererPatchAnchors = disablePet
    ? rendererPatchAnchors
    : rendererPatchAnchors.filter((anchor) => !petOnlyPatchAnchors.has(anchor));
  const patchCodexRendererAsset = (source) => {
    if (!activeRendererPatchAnchors.some((anchor) => source.includes(anchor))) return source;
    let patched = source;
    let nativeCustomProviderModelAccess = false;
    if (!source.includes("/*codey-app-server-manager-registry*/")
      && source.includes("inactiveThreadUnsubscriber.clearConversationStreamOwnership")
      && (source.includes("getStreamRole(") || source.includes("hasLocalHistorySubscription("))
      && source.includes("updateConversationState(")) {
      // 在原生管理器被读取时登记真实实例，避免依赖模块导出名和 React 结构。
      // 登记失败不得影响原生读取，也不允许已销毁实例覆盖新管理器。
      patched = replaceUniqueRendererGate(
        patched,
        /getConversation\(([$A-Z_a-z][$\w]*)\)\{return this\.threadStore\.getConversation\(\1\)\}/g,
        (_match, id) => `getConversation(${id}){/*codey-app-server-manager-registry*/try{if(this.disposed!==true&&this.getHostId()===\`local\`){let __codeyManagers=globalThis.__codeyAppServerManagers;if(__codeyManagers==null)globalThis.__codeyAppServerManagers=__codeyManagers=new Map;if(__codeyManagers instanceof Map)__codeyManagers.set(\`local\`,this)}}catch{}return this.threadStore.getConversation(${id})}`,
        "app server manager registry",
      );
    }
    if (
      source.includes("codex-message-from-view")
      && source.includes("sendMessageFromView")
      && source.includes("Failed to send message from view")
      && !/sendMessageFromView&&/.test(source)
    ) {
      // 原生渲染器先通过 Electron 发送请求，再发出视图事件。
      // 在桥接边界调用可选改写，使模型目录跟踪能够观察实际发送的消息。
      patched = replaceUniqueRendererGate(
        patched,
        /if\(([$A-Z_a-z][$\w]*)\?\.sendMessageFromView\)\{let ([$A-Z_a-z][$\w]*)=([$A-Z_a-z][$\w]*);\1\.sendMessageFromView\(\2\)\.catch\(([$A-Z_a-z][$\w]*)=>\{/g,
        (_match, bridgeName, messageName, sourceName, errorName) =>
          `if(${bridgeName}?.sendMessageFromView){let ${messageName}=globalThis.__codeyModelWhitelistPatch?.rewriteOutgoingMessage?.(${sourceName})??${sourceName};${bridgeName}.sendMessageFromView(${messageName}).catch(${errorName}=>{`,
        "model route bridge preflight",
      );
    }
    if (source.includes("codex-message-from-view") && source.includes("sendMessageFromView")
      && source.includes("Failed to send message from view") && /sendMessageFromView&&/.test(source)
      && !source.includes("sendMessageFromView(globalThis.__codeyModelWhitelistPatch")) {
      patched = replaceUniqueRendererGate(
        patched,
        /\b([$A-Z_a-z][$\w]*)\?\.sendMessageFromView&&\(\1\.sendMessageFromView\(([$A-Z_a-z][$\w]*)\)\.catch\(/g,
        (_match, bridge, message) => `${bridge}?.sendMessageFromView&&(${bridge}.sendMessageFromView(globalThis.__codeyModelWhitelistPatch?.rewriteOutgoingMessage?.(${message})??${message}).catch(`,
        "model route bridge preflight",
      );
    }
    const transportClient = source.includes('this.transport("mcp-request",');
    if (
      source.includes("AppServerRequestClient is missing a message dispatcher")
      && source.includes("mcp_request_enqueued")
      && (transportClient || /this\.dispatchMessage\?\.\([`"]mcp-request[`"]/.test(source))
    ) {
      // 新版宿主共用同一传输层，仅让本机模型目录参与请求与结果改写。
      const localOnly = transportClient ? 'if(this.hostId==="local")' : "";
      if (!source.includes("let __codeyRoute=globalThis.__codeyModelWhitelistPatch")) {
        // 当前 Codex 可直接通过 AppServerRequestClient 创建会话。
        // 入队时的可选改写只供模型目录跟踪使用，不能改变用户的请求目的地。
        patched = replaceUniqueRendererGate(
          patched,
          transportClient
            ? /(enqueueRequest\(([$\w]+),([$\w]+),([$\w]+),[$\w]+=([$\w]+)=>\{const ([$\w]+)=\{(?:\.\.\.this\.isBrowserSubmission\(\2,\4\)\?\{isUserSubmission:!0\}:\{\},\.\.\.null==\4\.authorizeDispatch\?\{\}:\{authorizeDispatch:\4\.authorizeDispatch\},)?request:\5,hostId:this\.hostId,[^;]{0,1500}?widget:\4\.widget\};if\("function"!=typeof this\.transport\)return this\.transport\?\.request\(\6\);this\.transport\("mcp-request",\6\)\},[$\w]+=null,[$\w]+\)\{)/g
            : /(enqueueRequest\(([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*=>\{this\.dispatchMessage\?\.\([`"]mcp-request[`"],\{request:[$A-Z_a-z][$\w]*,hostId:this\.hostId,[\s\S]{0,1500}?widget:\4\?\.widget\}\)\},[$A-Z_a-z][$\w]*=null(?:,[$A-Z_a-z][$\w]*)?\)\{)/g,
          (_match, prefix, methodName, paramsName) =>
            `${prefix}${localOnly}{let __codeyRoute=globalThis.__codeyModelWhitelistPatch?.rewriteOutgoingMessage?.({type:\`mcp-request\`,request:{method:${methodName},params:${paramsName}}});if(__codeyRoute?.request){${methodName}=__codeyRoute.request.method??${methodName},${paramsName}=__codeyRoute.request.params??${paramsName}}}`,
          "app server request route preflight",
        );
      }
      if (!source.includes("globalThis.__codeyModelWhitelistPatch?.trackOutgoingMessage?.({type:`mcp-request`")) {
        // 预检发生在分配请求编号之前；创建后登记实际请求以关联模型目录回复，
        // 保留用户的 modelProvider。
        patched = replaceUniqueRendererGate(
          patched,
          transportClient
            ? /(let\{request:([$\w]+),promise:[$\w]+\}=this\.createRequest\([^;]{1,256}\)),(?=[$\w]+=\{dispatch:\(\)=>\{)/g
            : /(let\{request:([$A-Z_a-z][$\w]*),promise:[$A-Z_a-z][$\w]*\}=this\.createRequest\([^;]{1,256}\);)/g,
          (_match, createRequest, requestName) =>
            `${createRequest}${transportClient ? ";" : ""}${localOnly}globalThis.__codeyModelWhitelistPatch?.trackOutgoingMessage?.({type:\`mcp-request\`,request:${requestName}});${transportClient ? "let " : ""}`,
          "app server request identity tracking",
        );
      }
      if (!source.includes("/*codey-request-result*/")) {
        // 异步结果的使用方先于诊断事件更新 React Query。
        // 在结果解析边界改写模型目录，避免原生结果覆盖当前线路目录。
        patched = replaceUniqueRendererGate(
          patched,
          [{
            pattern: /("completed"===(?<outcome>[$A-Z_a-z][$\w]*)\.type\?(?<req>[$A-Z_a-z][$\w]*)\.resolve\()(\k<outcome>\.result)(\):\k<req>\.reject\([$A-Z_a-z][$\w]*\),this\.emitRequestLifecycleEvent\(\{\.\.\.\k<outcome>,id:[$A-Z_a-z][$\w]*,endedAtMs:[$A-Z_a-z][$\w]*,hostId:this\.hostId,method:\k<req>\.method)/g,
            replacement: (...args) => {
              const [, prefix, , , resultExpr, suffix] = args;
              const { req } = args.at(-1);
              const remote = transportClient ? `this.hostId!=="local"?${resultExpr}:` : "";
              return `${prefix}/*codey-request-result*/${remote}${resultExpr}=globalThis.__codeyModelWhitelistPatch?.rewriteIncomingResult?.(${req}.method,${resultExpr})??${resultExpr}${suffix}`;
            },
          }, {
            pattern: /(([$A-Z_a-z][$\w]*)\.resolve\()([$A-Z_a-z][$\w]*)(\),this\.emitRequestLifecycleEvent\(\{type:[`"]completed[`"],hostId:this\.hostId,method:\2\.method)/g,
            replacement: (_match, prefix, requestName, resultName, suffix) =>
              `${prefix}/*codey-request-result*/${resultName}=globalThis.__codeyModelWhitelistPatch?.rewriteIncomingResult?.(${requestName}.method,${resultName})??${resultName}${suffix}`,
          }],
          null,
          "app server model result rewrite",
        );
      }
    }
    if (
      disablePet
      && source.includes("settings.")
      && (source.includes("codex-avatar") || source.includes("codex-pet-assets")
        || source.includes("avatar-mascot-button") || source.includes("use-avatar-options"))
      && /settings\.(?:(?:appearance|personalization)\.)?(?:pets|mini)(?:[."`]|$)/.test(source)
      && petRendererResourceImport.test(source)
    ) {
      // 宠物设置页静态导入预览相关资源，挂载后隐藏控件无法阻止资源加载。
      // 将设置页依赖替换成可调用、可迭代的空实现；语音仍使用共享头像浮层。
      patched = replacePetRendererResourceImports(
        patched,
        "pet settings avatar resources",
      );
    }
    if (
      disablePet
      && source.includes("electron-avatar-overlay-restore-ready")
      && /[`"]electron-avatar-overlay-restore-ready[`"]/.test(source)
      && source.includes("shouldPrewarmAvatarOverlay:")
    ) {
      // 跳过隐藏头像浮窗的自动预热；语音仍按需创建共享浮窗。
      patched = replaceUniqueRendererGate(
        patched,
        /([`"]electron-avatar-overlay-restore-ready[`"],\{[^{}]*?\bshouldPrewarmAvatarOverlay:)[^,{}]+/g,
        (_match, prefix) => `${prefix}!1`,
        "avatar overlay prewarm",
      );
    }
    if (
      (
        source.includes("forcePricingRefreshInBackground")
        || source.includes("isPrewarm:")
          && /[`"]use_embedded_credit_checkout[`"]/.test(source)
      )
      && /[`"]use_embedded_checkout[`"]/.test(source)
      && !/=!1&&[$A-Z_a-z][$\w]*\?\.get\("use_embedded_checkout",!1\)/.test(source)
    ) {
      // 账号命中内嵌结账实验时，Codex 会在后台把 chatgpt.com 定价页预载进隐藏
      // webview 并常驻（独立渲染进程）。只去掉这份后台预取：打开定价页时原生仍按
      // 路由直接加载，离开后不再保留隐藏副本。
      patched = replaceUniqueRendererGate(
        patched,
        [{
          pattern: /([$A-Z_a-z][$\w]*)=![$A-Z_a-z][$\w]*\(\)&&[^;]{0,600}?\.get\(`use_embedded_checkout`,!1\)\?[$A-Z_a-z][$\w]*\(\{currentPlan:[^;]{0,200}?\}\):null/g,
          replacement: (_match, desired) => `${desired}=null`,
        }, {
          // Codex 26.1029 把 URL 构造内联成函数表达式；让条件恒假即得 null。
          pattern: /\b([$A-Z_a-z][$\w]*)=(?=!\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)\(\)&&[^;]{0,600}?\.get\("use_embedded_checkout",!1\)\?function\(\{currentPlan:)/g,
          replacement: (_match, desired) => `${desired}=!1&&`,
        }, {
          // Codex 26.1106 把定价页和额度购买页合并成一个结账组件，任一实验条件
          // 为真即挂载隐藏的预热 webview。让定价页条件恒假；展示路由照常加载。
          pattern: /\b([$A-Z_a-z][$\w]*)=(?=[$A-Z_a-z][$\w]*\?\.get\("use_embedded_checkout",!1\)===!0&&)/g,
          replacement: (_match, enabled) => `${enabled}=!1&&`,
        }],
        null,
        "pricing webview prewarm",
      );
    }
    if (
      source.includes("isPrewarm:")
      && /[`"]use_embedded_credit_checkout[`"]/.test(source)
      && !source.includes("checkout-webview-presentation-changed")
      && !/&&\(!0\|\|[^;]{0,600}?[`"]use_embedded_credit_checkout[`"]/.test(source)
      && !/=!1&&(?:[$A-Z_a-z][$\w]*&&)?[$A-Z_a-z][$\w]*\?\.get\("use_embedded_credit_checkout",!1\)/.test(source)
    ) {
      // 额度购买页同理：未展示时不再挂载隐藏的预热 webview，展示时照常加载。
      patched = replaceUniqueRendererGate(
        patched,
        [{
          pattern: /,!([$A-Z_a-z][$\w]*)&&\((?=[^;]{0,600}?\.get\([`"]use_embedded_credit_checkout[`"],!1\)\)\)return null;)/g,
          replacement: (_match, presented) => `,!${presented}&&(!0||`,
        }, {
          // Codex 26.1106 的合并结账组件：让额度购买页条件恒假。
          pattern: /\b([$A-Z_a-z][$\w]*)=(?=(?:[$A-Z_a-z][$\w]*&&)?[$A-Z_a-z][$\w]*\?\.get\("use_embedded_credit_checkout",!1\)===!0[,;])/g,
          replacement: (_match, enabled) => `${enabled}=!1&&`,
        }],
        null,
        "credit checkout webview prewarm",
      );
    }
    if (
      (((source.includes("checkout-webview-presentation-changed") || source.includes(".setCheckoutPresentation("))
        && source.includes("isPrewarm:")) || (source.includes("CheckoutPersonalWebviewHost") && source.includes("isPrewarm:!0")))
      && !source.includes("/*codey-personal-checkout-prewarm*/")
    ) {
      // Codex 26.1111 起个人版定价与额度充值共用 CheckoutPersonalWebviewHost：
      // 仅在存在实际路由参数时启用宿主，并跳过伴随挂载的隐藏预热 webview。
      patched = replaceUniqueRendererGate(
        patched,
        /,([$A-Z_a-z][$\w]*)=null!=([$A-Z_a-z][$\w]*)\|\|[$A-Z_a-z][$\w]*\|\|[$A-Z_a-z][$\w]*;(?=return\s*[^;]{0,300}?\{chatGptOrigin:[$A-Z_a-z][$\w]*,enabled:\1,search:\2\})/g,
        (_match, enabled, search) => `,${enabled}=/*codey-personal-checkout-prewarm*/null!=${search};`,
        "personal checkout webview prewarm",
      );
      patched = replaceUniqueRendererGate(
        patched,
        /(\b[$A-Z_a-z][$\w]*=)\(0,[$A-Z_a-z][$\w]*\.jsx\)\([`"]div[`"],\{[`"]aria-hidden[`"]:!0,inert:!0,className:[`"]pointer-events-none invisible fixed inset-0[`"],children:\(0,[$A-Z_a-z][$\w]*\.jsx\)\([$A-Z_a-z][$\w]*,\{isPrewarm:!0,partition:[$A-Z_a-z][$\w]*,search:[$A-Z_a-z][$\w]*\}\)\}\)/g,
        (_match, assign) => `${assign}null`,
        "personal checkout prewarm element",
      );
    }
    if (source.includes("threadScroll.restore") && source.includes("threadScroll.initialRead")
      && source.includes("previousViewportHeightPx:")) {
      if (!source.includes("/*codey-scroll-restore-distance*/")) {
        // 顶部和阅读锚点各有自己的恢复距离，先选分支可以省去即将被覆盖的尺寸读取。
        // 26.1117 起恢复调用前多一句读取 scrollTop，旧版直接把距离交给保存函数。
        const distance = new RegExp([
          String.raw`,(?<distance>[$\w]+)=(?<saved>null==[$\w]+\?[$\w]+:Math\.max\(0,(?<rail>[$\w]+)\.scrollHeight-\k<rail>\.clientHeight-[$\w]+\));`,
          String.raw`(?<top>"top"===[$\w]+)\?\k<distance>=(?<maximum>Math\.max\(0,\k<rail>\.scrollHeight-\k<rail>\.clientHeight\)):`,
          String.raw`(?<anchored>[$\w]+&&null!=(?<anchor>[$\w]+\.current))&&\(\k<distance>=(?<anchoredValue>\k<anchor>\+\([$\w]+\(\)\?\.getHeightPx\(\)\?\?0\))\)[,;]`,
          String.raw`(?=(?:[$\w]+\(\k<distance>\),|let [$\w]+=\k<rail>\.scrollTop;)(?:\(0,[$\w]+\.[$\w]+\)|[$\w]+\.[$\w]+)\("threadScroll\.restore")`,
        ].join(""), "g");
        patched = replaceUniqueRendererGate(
          patched,
          distance,
          (...args) => {
            const { distance, top, maximum, anchored, anchoredValue, saved } = args.at(-1);
            return `,${distance}=/*codey-scroll-restore-distance*/${top}?${maximum}:${anchored}?${anchoredValue}:${saved};`;
          },
          "thread scroll restoration distance",
        );
      }
      if (!source.includes("__codeyViewportHeight")) {
        patched = replaceUniqueRendererGate(
          patched,
          /let ([$\w]+)=([$\w]+)!==([$\w]+)\.clientHeight;if\(\2=\3\.clientHeight,\1&&0===\2\)/g,
          (_match, changed, previous, viewport) =>
            `let __codeyViewportHeight=${viewport}.clientHeight,${changed}=${previous}!==__codeyViewportHeight;${previous}=__codeyViewportHeight;if(${changed}&&0===${previous})`,
          "thread resize viewport height",
        );
      }
      if (!source.includes("/*codey-scroll-pinned-top*/")) {
        // 顶部固定时直接按可滚动范围定位，不先读取只在其他分支使用的距底距离。
        patched = replaceUniqueRendererGate(
          patched,
          /(let [$\w]+=\(0,[$\w]+\.[$\w]+\)\(([$\w]+)\);)(if\("top"===([$\w]+)&&[$\w]+\.current\[\4\]\)return void [$\w]+\(Math\.max\(0,\2\.scrollHeight-\2\.clientHeight\),"instant"\);)(?=if\("bottom"===\4&&)/g,
          (_match, distanceRead, _viewport, pinnedTop) =>
            `/*codey-scroll-pinned-top*/${pinnedTop}${distanceRead}`,
          "thread resize pinned top",
          true,
        );
      }
    }
    if (
      !source.includes("/*codey-pierre-pool-size*/")
      && source.includes("totalASTLRUCacheSize:")
      && source.includes("workerFactory:")
      && source.includes("poolSize:")
    ) {
      // 代码高亮与 diff 池收敛到单常驻 Web Worker 且限制 AST LRU 缓存容量，减少线程与内存占用。
      patched = replaceUniqueRendererGate(
        patched,
        /(\{workerFactory:[$A-Z_a-z][$\w]*,poolSize:)[1-9]\d*(,totalASTLRUCacheSize:)(\d+)(?=[,}])/g,
        (_match, prefix, mid, cache) => `${prefix}/*codey-pierre-pool-size*/1${mid}${Math.min(32, Number(cache))}`,
        "syntax highlight worker pool",
      );
    }
    if (
      !source.includes("/*codey-shiki-tokenize-time-limit*/")
      && source.includes("tokenizeTimeLimit:0")
      && source.includes("tokenizeMaxLineLength:")
      && source.includes("cssVariablePrefix:")
    ) {
      // 恢复 Shiki 单行语法高亮超时上限（250ms），避免超长单行或病理正则让 Worker 持续满载卡死（#55225）。
      patched = replaceUniqueRendererGate(
        patched,
        /(cssVariablePrefix:(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*|[$A-Z_a-z][$\w]*)\("token"\),tokenizeMaxLineLength:[$A-Z_a-z][$\w]*,tokenizeTimeLimit:)0\b/g,
        (_match, prefix) => `${prefix}/*codey-shiki-tokenize-time-limit*/250`,
        "shiki tokenize time limit",
      );
    }
    if (
      !source.includes("/*codey-long-line-editor*/")
      && source.includes('"data-pierre-editor-surface"')
      && source.includes("disableWorkerPool:!0")
      && source.includes(".fileOptions,diffStyle:")
      && source.includes("useTokenTransformer:!")
    ) {
      // Pierre 编辑模式在主线程处理整行，分词上限按行数计算。超长首行改用纯文本横向滚动（#68919）。
      patched = replaceUniqueRendererGate(
        patched,
        /(options:\{(?:searchOptions:\{disableShortcuts:!0\},)?\.\.\.[$\w]+,\.\.\.([$\w]+)\.fileOptions,)(?=diffStyle:"split"===[^;]{0,600}?useTokenTransformer:!(?<state>[$\w]+)\.isReadOnly\|\|"markdown"===[$\w]+&&\2\.fileOptions\.useTokenTransformer\})/g,
        (...args) => {
          const { state } = args.at(-1);
          const text = `${state}.file?.contents`;
          return `${args[1]}/*codey-long-line-editor*/...null==${state}.externalReview&&null==${state}.selectionReview&&${text}.length>=1048576&&!/[\\r\\n]/.test(${text}.slice(0,1048576))?{overflow:"scroll",tokenizeMaxLength:0}:null,`;
        },
        "large single-line file editor",
      );
    }
    if (!source.includes("/*codey-file-copy*/")
      && source.includes("workspace-file-copy-contents") && source.includes(".getQueryData(")
      && source.includes(".FIVE_SECONDS") && source.includes(".contents)")) {
      // 聊天文件菜单与审查面板共用复制入口。云端分支已在此之前返回。
      patched = replaceUniqueRendererGate(
        patched,
        /(let (?<options>[$\w]+)=[$\w]+\.[$\w]+\(\{hostId:(?<host>[$\w]+),path:(?<path>[$\w]+)\}\),(?<cached>[$\w]+)=(?<client>[$\w]+)\.getQueryData\(\k<options>\.queryKey\);return )(?<copy>null!=\k<cached>\?(?<clipboard>[$\w]+)\.[$\w]+\(\k<cached>\.contents\):\k<clipboard>\.[$\w]+\(\k<client>\.fetchQuery\(\{\.\.\.\k<options>,gcTime:[$\w]+\.[$\w]+\.FIVE_SECONDS\}\)\.then\(\(\{contents:(?<text>[$\w]+)\}\)=>\k<text>\)\))/g,
        (...args) => {
          const { host, path, copy } = args.at(-1);
          return `${args[1]}/*codey-file-copy*/((__copy)=>"local"===(${host}??"local")&&globalThis.__codeySharedRuntime?.copyLocalFileContents?globalThis.__codeySharedRuntime.copyLocalFileContents(${path},__copy):__copy())(()=>${copy})`;
        },
        "local workspace file copy",
      );
    }
    if (
      !source.includes("/*codey-orbit-preload-skip*/")
      && source.includes("orbit-character-preloaded")
      && source.includes("allow-same-origin")
    ) {
      // Orbit 角色预热会挂载隐藏的 cross-origin-isolated iframe 拉起独立 WASM 线程，改为按需打开再加载。
      patched = replaceUniqueRendererGate(
        patched,
        /function ([$A-Z_a-z][$\w]*)\(\)\{let [$A-Z_a-z][$\w]*=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(\);if\([`"]u[`"]<typeof document\|\|null==[$A-Z_a-z][$\w]*\|\|\([$A-Z_a-z][$\w]*\.prefetch\(\),[$A-Z_a-z][$\w]*\)\)return;[\s\S]{0,1200}?[`"]orbit-character-preloaded[`"]===[$A-Z_a-z][$\w]*\.data&&[$A-Z_a-z][$\w]*\(\)\},\{signal:[$A-Z_a-z][$\w]*\.signal\}\),window\.addEventListener\([`"]pagehide[`"],[$A-Z_a-z][$\w]*,\{once:!0,signal:[$A-Z_a-z][$\w]*\.signal\}\),document\.body\.append\([$A-Z_a-z][$\w]*\)\}/g,
        (_match, fnName) => `function ${fnName}(){/*codey-orbit-preload-skip*/}`,
        "orbit character preload iframe",
      );
    }
    if (
      !source.includes("/*codey-startup-prefetch-skip*/")
      && /[`"]general-settings[`"],[`"]appearance[`"],[`"]keyboard-shortcuts[`"]/.test(source)
    ) {
      // 启动阶段会批量预加载数十个设置页与对话框分包，改为打开对应页面时再按需拉取。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(function [$\w]+\(\)\{)[$\w]+\.[\w$]+(?=\|\|\([$\w]+\.[\w$]+\.prefetch\(\),function\(\)\{for\(let [$\w]+ of\([^;{}]{0,800}"general-settings","appearance","keyboard-shortcuts"\]\)\))/g,
            replacement: (_, head) => `${head}/*codey-startup-prefetch-skip*/!0`,
          },
          {
            pattern: /function ([$A-Z_a-z][$\w]*)\(\)\{[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\.prefetch\(\),function\(\)\{for\(let [$A-Z_a-z][$\w]* of\([^;]{0,800}?\[(?:\(0,[$\w]+\.[$\w]+\)\(\),)?[`"]general-settings[`"],[`"]appearance[`"],[`"]keyboard-shortcuts[`"]\]\)\)[\s\S]{0,3200}?\.then\((?:[$A-Z_a-z][$\w]*\.bind\([$A-Z_a-z][$\w]*,[`"][^`"]+[`"]\)|\(\)=>[$A-Z_a-z][$\w]*\([`"][^`"]+[`"]\))\)\.catch\(\(\)=>void 0\)\}\(\)\}/g,
            replacement: (_match, fnName) => `function ${fnName}(){/*codey-startup-prefetch-skip*/}`,
          },
        ],
        null,
        "startup secondary route prefetch",
      );
    }
    if (
      !source.includes("/*codey-sentry-loaf-skip*/")
      && source.includes("auto.ui.browser.metrics")
      && /PerformanceObserver\.supportedEntryTypes\.includes\([`"]long-animation-frame[`"]\)/.test(source)
    ) {
      // 禁用 Sentry 长动画帧与长任务常驻监控，避免每次长帧在主线程分配归因跨度。
      patched = replaceUniqueRendererGate(
        patched,
        /[$A-Z_a-z][$\w]*&&[$A-Z_a-z][$\w]*\.PerformanceObserver&&PerformanceObserver\.supportedEntryTypes&&PerformanceObserver\.supportedEntryTypes\.includes\([`"]long-animation-frame[`"]\)\?new PerformanceObserver\([\s\S]{0,1200}?\)\.observe\(\{type:[`"]long-animation-frame[`"],buffered:!0\}\):[$A-Z_a-z][$\w]*&&[$A-Z_a-z][$\w]*\([`"]longtask[`"],\([\s\S]{0,600}?op:[`"]ui\.long-task[`"][^;]{0,180}?\}\}\)\}\}\)/g,
        "(void 0/*codey-sentry-loaf-skip*/)",
        "sentry loaf observer",
      );
    }
    if (
      !source.includes("/*codey-orbit-nav-prefetch-skip*/")
      && source.includes("orbit.navigation")
      && source.includes(".prefetch()")
      && /[`"]general-settings[`"],[`"]appearance[`"],[`"]keyboard-shortcuts[`"]/.test(source)
    ) {
      // 启动阶段会为 orbit 导航额外预取多个分包与状态，改为进入页面时再按需拉取。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(let ([$\w]+)=[^;{}]{1,100}\{name:"orbit\.navigation"\}\)\?\.isCapable;[$\w]+\[\d+\]!==\2\?\([$\w]+=\(\)=>\{)![$\w]+\.[\w$]+(?=&&\2&&\([$\w]+\.[\w$]+\.prefetch\(\),)/g,
            replacement: (_, head) => `${head}/*codey-orbit-nav-prefetch-skip*/!1`,
          },
          {
            pattern: /(let ([$A-Z_a-z][$\w]*)=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*,\{name:[`"]orbit\.navigation[`"]\}\)\?\.isCapable;[$A-Z_a-z][$\w]*\[\d+\]!==\2\?\(([$A-Z_a-z][$\w]*)=\(\)=>\{)\2&&\([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\.prefetch\(\),[\s\S]{0,200}?\.catch\(\(\)=>void 0\)\)(\},)/g,
            replacement: (_match, prefix, _capable, _effectVar, suffix) =>
              `${prefix}/*codey-orbit-nav-prefetch-skip*/${suffix}`,
          },
        ],
        null,
        "orbit navigation startup prefetch",
      );
    }
    if (
      !source.includes("/*codey-frame-gap-observer-skip*/")
      && source.includes("durationThreshold:16")
      && source.includes("PerformanceEventTiming")
      && source.includes("eventsSupported:")
    ) {
      // 交互卡顿采样器在每个交互期间维持全帧率 rAF 循环和 16ms 事件观察器；遥测已关闭，直接返回空句柄。
      patched = replaceUniqueRendererGate(
        patched,
        /([$A-Z_a-z][$\w]*):function\(([$A-Z_a-z][$\w]*)\)\{return 0===([$A-Z_a-z][$\w]*)\.size&&\([$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\([`"]event[`"],[$A-Z_a-z][$\w]*\),document\.addEventListener\([`"]visibilitychange[`"],[$A-Z_a-z][$\w]*\),[$A-Z_a-z][$\w]*\(\)\),\3\.add\(\2\),\{eventsSupported:null!=[$A-Z_a-z][$\w]*,stop:\(\)=>\{\3\.has\(\2\)&&\([\s\S]{0,240}?document\.removeEventListener\([`"]visibilitychange[`"],[$A-Z_a-z][$\w]*\),[$A-Z_a-z][$\w]*\(\)\)\)\}\}\}/g,
        (_match, exportName) => `${exportName}:function(){/*codey-frame-gap-observer-skip*/return{eventsSupported:!1,stop(){}}}`,
        "frame gap event observer",
      );
    }
    if (
      !source.includes("/*codey-startup-event-observer-skip*/")
      && source.includes("durationThreshold:16")
      && source.includes("this.eventObserver=new PerformanceObserver")
    ) {
      // 启动阶段会创建 30 秒的 16ms 交互事件 PerformanceObserver 收集首屏遥测，停用观察器但保留启动完成流程。
      patched = replaceUniqueRendererGate(
        patched,
        /try\{[`"]u[`"]>typeof PerformanceObserver&&PerformanceObserver\.supportedEntryTypes\?\.includes\([`"]event[`"]\)&&\(this\.eventObserver=new PerformanceObserver\([$A-Z_a-z][$\w]*=>this\.addEvents\([$A-Z_a-z][$\w]*\.getEntries\(\)\)\),this\.eventObserver\.observe\(\{type:[`"]event[`"],buffered:!0,durationThreshold:16\}\),this\.interactions\.supported=!0\)\}catch\{this\.eventObserver\?\.disconnect\(\),this\.eventObserver=void 0\}/g,
        "/*codey-startup-event-observer-skip*/void 0;",
        "startup event observer",
      );
    }
    if (
      !source.includes("/*codey-hang-detect-skip*/")
      && !source.includes("/*codey-hang-detection-skip*/")
      && source.includes("EventLoopBlockRenderer")
      && source.includes("rendererHangDetectionEnabled")
    ) {
      // 禁用渲染进程事件循环卡顿探测（每 500ms 发送 IPC 心跳并触发 V8 栈采样）。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<![!.\w$])[$A-Z_a-z][$\w]*\.rendererHangDetectionEnabled(?=(?:\)\s*(?:\{|!function\(|function\()|&&function\()[\s\S]{0,320}?name:[`"]EventLoopBlockRenderer[`"])/g,
        "/*codey-hang-detect-skip*/!1",
        "renderer hang detection",
      );
    }
    if (
      !source.includes("/*codey-interaction-loaf-skip*/")
      && /ensureObserver\([`"]long-animation-frame[`"]\)/.test(source)
      && /ensureObserver\([`"]longtask[`"]\)/.test(source)
    ) {
      // 交互跟踪器每次启动都额外创建 longtask / LoAF PerformanceObserver 并缓存记录，直接返回不支持。
      patched = replaceUniqueRendererGate(
        patched,
        /ensureObserver\(([$A-Z_a-z][$\w]*)\)\{try\{if\(!this\.isSupported\(\1\)\)return!1\}catch\{return!1\}if\(null!=\([`"]longtask[`"]===\1\?this\.longTaskObserver:this\.longAnimationFrameObserver\)\)return!0;[\s\S]{0,400}?this\.longAnimationFrameObserver=[$A-Z_a-z][$\w]*,!0\}catch\{return!1\}\}/g,
        (_match, kind) => `ensureObserver(${kind}){/*codey-interaction-loaf-skip*/return!1}`,
        "interaction loaf observers",
      );
    }
    if (
      !source.includes("/*codey-pending-observations-sampler-skip*/")
      && source.includes("_pending_observations")
      && source.includes("pending_age_ms")
    ) {
      // 协同编辑观测跟踪器在存在未结束观测时会每 10s 轮询并绑定整组文档可见性监听，保留 ping 心跳，停用定时采样。
      patched = replaceUniqueRendererGate(
        patched,
        /1===([$A-Z_a-z][$\w]*)\.size&&\([$A-Z_a-z][$\w]*=setInterval\(\(\)=>\{for\(let [$A-Z_a-z][$\w]* of\[\.\.\.\1\]\)[$A-Z_a-z][$\w]*\.sample\(\)\},1e4\),[\s\S]{0,240}?window\.addEventListener\([`"]pagehide[`"],[$A-Z_a-z][$\w]*,!0\)\)/g,
        "/*codey-pending-observations-sampler-skip*/0",
        "codex pages pending observation sampler",
      );
    }
    if (source.includes("Reached the post-login Statsig bootstrap deadline")
      && source.includes(".abort(") && !source.includes("/*codey-statsig-bootstrap-deadline*/")) {
      patched = replaceUniqueRendererGate(
        patched,
        /(Error\([`"]Reached the post-login Statsig bootstrap deadline[`"]\)\)\)\},)(\d+(?:e\d+)?)(?=\))/g,
        (match, head, ms) => Number(ms) > 12000 ? `${head}/*codey-statsig-bootstrap-deadline*/12e3` : match,
        "statsig post-login bootstrap deadline",
      );
    }
    if (source.includes("Timed out while fetching post-login Statsig bootstrap")
      && source.includes(".abort(") && !source.includes("/*codey-statsig-bootstrap-attempt*/")) {
      patched = replaceUniqueRendererGate(
        patched,
        /(\.abort\(Error\([`"]Timed out while fetching post-login Statsig bootstrap[`"]\)\)\},)(\d+(?:e\d+)?)(?=\))/g,
        (match, head, ms) => Number(ms) > 8000 ? `${head}/*codey-statsig-bootstrap-attempt*/8e3` : match,
        "statsig post-login bootstrap attempt",
      );
    }
    if (
      !patched.includes("/*codey-statsig-bootstrap-deadline*/")
      && !patched.includes("/*codey-statsig-bootstrap-attempt*/")
      && !source.includes(".abort(")
      && source.includes("Reached the post-login Statsig bootstrap deadline")
      && source.includes("Timed out while fetching post-login Statsig bootstrap")
    ) {
      // 登录态 Statsig 启动拉取默认阻塞最多 62.5s 才渲染路由，收敛上限让弱网快速回退默认配置。
      patched = replaceUniqueRendererGate(
        patched,
        /(Error\([`"]Reached the post-login Statsig bootstrap deadline[`"]\)\)\)\},)(?:[1-9]\d{4,}|[1-9]\d*e[4-9])(\);[\s\S]{0,600}?Error\([`"]Timed out while fetching post-login Statsig bootstrap[`"]\)\)\},)(?:[1-9]\d{3,}|[1-9]\d*e[4-9])(\)\})/g,
        (_match, deadlinePrefix, attemptPrefix, suffix) =>
          `${deadlinePrefix}/*codey-statsig-bootstrap-deadline*/12e3${attemptPrefix}/*codey-statsig-bootstrap-attempt*/8e3${suffix}`,
        "statsig post-login bootstrap timeout",
        true,
      );
    }
    if (
      !source.includes("/*codey-statsig-identity-nonblocking*/")
      && source.includes("CodexStatsigProvider.async.identity")
    ) {
      // 登录态 bootstrap 失败回退时只等本地令牌解析，不再串行阻塞等待同域名的远端账号检查。
      patched = replaceUniqueRendererGate(
        patched,
        /if\(([$A-Z_a-z][$\w]*)\|\|[$A-Z_a-z][$\w]*&&![$A-Z_a-z][$\w]*\)(?=\{let [$A-Z_a-z][$\w]*;return[^}]{0,260}?debugName:[`"]CodexStatsigProvider\.async\.identity[`"])/g,
        (_match, localAccountLoading) =>
          `if(${localAccountLoading}/*codey-statsig-identity-nonblocking*/)`,
        "statsig fallback identity non-blocking",
      );
    }
    if (
      !source.includes("/*codey-statsig-async-init-cap*/")
      && source.includes("useStatsigInternalClientFactoryAsync=function(")
      && source.includes(".initializeAsync().catch(")
    ) {
      // 回退或非登录态的异步客户端默认阻塞重试约 32s；超时后先以空评估置为 Ready 挂载界面，保留后台请求与自动刷新。
      patched = replaceUniqueRendererGate(
        patched,
        /(\buseStatsigInternalClientFactoryAsync=function\([$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*\)\{let ([$A-Z_a-z][$\w]*)=\(0,[$A-Z_a-z][$\w]*\.useMemo\)\([\s\S]{0,240}?\[[$A-Z_a-z][$\w]*,([$A-Z_a-z][$\w]*)\]=\(0,[$A-Z_a-z][$\w]*\.useState\)\([`"]Ready[`"]!==\2\.loadingStatus\);return\(0,[$A-Z_a-z][$\w]*\.useMemo\)\(\(\)=>\{)[`"]Ready[`"]!==\2\.loadingStatus&&\2\.initializeAsync\(\)\.catch\(([$A-Z_a-z][$\w]*\.Log\.error)\)\.finally\(\(\)=>\3\(!1\)\)(\},\[\]\),\{client:\2,isLoading:[$A-Z_a-z][$\w]*\}\})/g,
        (_match, prefix, clientName, setLoadingName, logErrorExpr, suffix) =>
          `${prefix}"Ready"!==${clientName}.loadingStatus&&(()=>{/*codey-statsig-async-init-cap*/let __codeyDone=!1,__codeyFinish=()=>{__codeyDone||(__codeyDone=!0,clearTimeout(__codeyTimer),"Loading"===${clientName}.loadingStatus&&typeof ${clientName}._finalizeUpdate==="function"&&${clientName}._finalizeUpdate(null),${setLoadingName}(!1))},__codeyTimer=setTimeout(__codeyFinish,3000);${clientName}.initializeAsync().catch(${logErrorExpr}).finally(__codeyFinish)})()${suffix}`,
        "statsig async client init cap",
      );
    }
    if (
      !source.includes("/*codey-supported-reasoning-clamp*/")
      && source.includes("isWaitingForFallback:")
      && source.includes("catalogDefaultModel:")
      && source.includes("catalogModels:")
    ) {
      // 草稿与内存覆盖合并后可能残留上个模型的 reasoningEffort（如 none / minimal），
      // 仅在目录明确列出非空 supportedReasoningEfforts 且不包含当前档位时收敛（#68120）。
      patched = replaceUniqueRendererGate(
        patched,
        /let (?<optsDecl>[$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\?\.options),(?<resolved>[$A-Z_a-z][$\w]*)=(?<resolvedExpr>(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\([$A-Z_a-z][$\w]*,(?<listData>[$A-Z_a-z][$\w]*),(?<baseSettings>[$A-Z_a-z][$\w]*)\)\?\?\k<baseSettings>),(?<modelsVar>[$A-Z_a-z][$\w]*)=\k<listData>\?\.models,/g,
        (...args) => {
          const { optsDecl, resolved, resolvedExpr, listData, modelsVar } = args.at(-1);
          return `let ${optsDecl},${resolved}=/*codey-supported-reasoning-clamp*/((__r,__ms)=>{if(null==__r?.reasoningEffort)return __r;let __m=__ms?.find(__x=>__x.model===__r.model),__s=__m?.supportedReasoningEfforts;if(!(__s?.length>0)||__s.some(__x=>__x.reasoningEffort===__r.reasoningEffort))return __r;let __d=__m.defaultReasoningEffort;return{...__r,reasoningEffort:null!=__d&&__s.some(__x=>__x.reasoningEffort===__d)?__d:__s.some(__x=>"medium"===__x.reasoningEffort)?"medium":__s[0].reasoningEffort}})(${resolvedExpr},${listData}?.models),${modelsVar}=${listData}?.models,`;
        },
        "model settings supported reasoning clamp",
      );
    }
    if (
      !source.includes("/*codey-saved-reasoning-fallback-clamp*/")
      && source.includes("defaultModel?.defaultReasoningEffort??\"medium\"")
      && source.includes("supportedReasoningEfforts?.map(")
      && source.includes("userSavedReasoningEffort:")
    ) {
      // 模型已命中目录但缺少有效默认档位时，禁止回退到不受支持的已保存 reasoningEffort（#68120）。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<head>function\(\{userSavedModelString:[$A-Z_a-z][$\w]*,userSavedReasoningEffort:(?<rEff>[$A-Z_a-z][$\w]*),listModelsData:(?<lData>[$A-Z_a-z][$\w]*)\}\)\{let (?<mObj>[$A-Z_a-z][$\w]*)=[\s\S]{0,180}?,(?<supp>[$A-Z_a-z][$\w]*)=\k<mObj>\?\.supportedReasoningEfforts\?\.map\([$A-Z_a-z][$\w]*=>[$A-Z_a-z][$\w]*\.reasoningEffort\),)(?<picked>[$A-Z_a-z][$\w]*)=null!=\k<rEff>&&null!=\k<supp>&&\k<supp>\.includes\(\k<rEff>\)\?\k<rEff>:\k<mObj>\?\.defaultReasoningEffort;return\{model:(?<modelExpr>[^,]+),reasoningEffort:\k<picked>\?\?\k<rEff>\?\?\k<lData>\?\.defaultModel\?\.defaultReasoningEffort\?\?"medium"(?<tail>,profile:null,isLoading:!1\}\})/g,
        (...args) => {
          const { head, rEff, lData, mObj, supp, picked, modelExpr, tail } = args.at(-1);
          return `${head}${picked}=/*codey-saved-reasoning-fallback-clamp*/null!=${rEff}&&null!=${supp}&&${supp}.includes(${rEff})?${rEff}:null!=${mObj}?.defaultReasoningEffort&&(!${supp}?.length||${supp}.includes(${mObj}.defaultReasoningEffort))?${mObj}.defaultReasoningEffort:${supp}?.length?${supp}.includes("medium")?"medium":${supp}[0]:void 0;return{model:${modelExpr},reasoningEffort:${picked}??(${supp}?.length?${supp}[0]:${rEff})??${lData}?.defaultModel?.defaultReasoningEffort??"medium"${tail}`;
        },
        "saved reasoning effort supported clamp",
      );
    }
    if (
      source.includes("setAppHost:function(")
      && source.includes("setAppServices:function(")
      && !source.includes("/*codey-app-services-bootstrap*/")
    ) {
      // 入口模块在桌面宿主注入 appServices 时第一时间导出引用，供正常退出与输入防超时共用。
      patched = replaceUniqueRendererGate(
        patched,
        /(setAppServices:function\(([$A-Z_a-z][$\w]*)\)\{)/g,
        (_match, head, arg) => `${head}/*codey-app-services-bootstrap*/globalThis.__codeyAppServices=${arg};`,
        "desktop appServices bootstrap export",
      );
    }
    if (!source.includes("/*codey-fork-effort*/")
      && source.includes("forkConversationActions.")
      && source.includes("sourceWorkspaceRoot:")
      && source.includes("?.latestReasoningEffort??null")
      && source.includes(".getThreadExecutionState(")) {
      // 只处理从会话菜单创建分支时的继承值，不动从指定轮次分支或显式传入的设置。
      patched = replaceUniqueRendererGate(
        patched,
        /((?:let |,)(?<state>[$\w]+)=await (?<rpc>[$\w]+)\.getThreadExecutionState\((?<thread>[$\w]+)\),[$\w]+=await [$\w]+\.[\w$]+\([$\w]+,(?<host>[$\w]+),\{sourceConversationId:\k<thread>,cwd:[^{};]{1,240},collaborationMode:[$\w]+,model:\k<state>\?\.latestModel\|\|void 0,reasoningEffort:)(?<effort>\k<state>\?\.latestReasoningEffort\?\?null)(?=\}\))/g,
        (...args) => {
          const { state, rpc, thread, host, effort } = args.at(-1);
          return `${args[1]}/*codey-fork-effort*/await(globalThis.__codeyModelWhitelistPatch?.hostedForkEffort?.(${rpc},${host},${thread},${state})??${effort})`;
        },
        "local fork reasoning after manual compaction",
      );
    }
    if (
      !source.includes("/*codey-ultra-full-access-confirm-skip*/") &&
      source.includes("onContinueWithFullAccess:") &&
      source.includes("onContinueWithFallback:") &&
      source.includes("selectComposerModelAndReasoningEffort:")
    ) {
      // 只替换确认弹窗的结果。保留宿主权限查询、策略校验和切换会话后的取消判断。
      patched = replaceUniqueRendererGate(
        patched,
        /("ultra"===[$\w]+&&\("ultra"!==[$\w]+\|\|[$\w]+\)\?async function\(\)\{[^{}]{0,260}?\.fullAccess;[^{}]{0,200}?if\(![$\w]+\)return [$\w]+\(\);let [$\w]+=)(?=await \([$\w]+=[\w$]+\(\),new Promise\(([$\w]+)=>\{[^{}]{0,150}\{canContinue:[^{}]{0,120},onContinueWithFullAccess:\(\)=>\2\("full-access"\),onContinueWithFallback:)/g,
        (_, head) => `${head}/*codey-ultra-full-access-confirm-skip*/globalThis.__codeySecurityWarningShield?.enabled===!0?"full-access":`,
        "ultra full-access confirmation skip",
      );
    }
    if (
      source.includes("Desktop host did not provide its AppServerManager service")
      && !source.includes("__codeyAppServerManagerHosted")
    ) {
      // 新版把 AppServerManager 放在桌面宿主进程，页面只拿到 RPC 存根，页面里
      // 打在请求客户端上的门禁不会经过。在宿主服务实际接入时留下标记供诊断。
      patched = replaceUniqueRendererGate(
        patched,
        /(if\((?:[$A-Z_a-z][$\w]*==null|null==[$A-Z_a-z][$\w]*)\)throw Error\([`"]Desktop host did not provide its AppServerManager service[`"]\);)/g,
        (_match, check) => `${check}globalThis.__codeyAppServerManagerHosted=true;`,
        "hosted app server manager marker",
      );
    }
    if (source.includes("Desktop host did not provide its AppServerManager service")
      && source.includes("rpc:") && (source.includes("directPortGeneration:")
        || (source.includes("cloudThreadDeletion:") && source.includes("asyncSnapshots:")))
      && !source.includes("globalThis.__codeyAppServerRequestClients=new Map")) {
      patched = replaceUniqueRendererGate(
        patched,
        /(let [$\w]+=\{hostId:(?<host>[$\w]+),rpc:(?<rpc>[$\w]+),(?:(?:[^{};]*,)?directPortGeneration:[$\w]+(?:,[^{};]*)?|cloudThreadDeletion:[$\w]+\.cloudThreadDeletion,\.\.\.[$\w]+,asyncSnapshots:[^{};]{1,100})\};)/g,
        (...args) => {
          const [, decl] = args;
          const { host, rpc } = args.at(-1);
          return `${decl}/*codey-hosted-client-register*/(globalThis.__codeyAppServerRequestClients??(globalThis.__codeyAppServerRequestClients=new Map)).set(${host},${rpc});`;
        },
        "hosted app server rpc client register",
      );
    }
    if (source.includes("Desktop host did not provide its AppServerManager service")
      && source.includes(".connection=null") && !source.includes("__codeyAppServerRequestClients?.delete")) {
      patched = replaceUniqueRendererGate(
        patched,
        /(=\((?<host>[$\w]+),(?<state>[$\w]+),[$\w]+\)=>\{let (?<prev>[$\w]+)=\k<state>\.connection;\k<state>\.connection=null,)/g,
        (...args) => {
          const [, prefix] = args;
          const { host, prev } = args.at(-1);
          return `${prefix}/*codey-hosted-client-cleanup*/null!=${prev}?.client&&globalThis.__codeyAppServerRequestClients?.get?.(${host})===${prev}.client&&globalThis.__codeyAppServerRequestClients?.delete?.(${host}),`;
        },
        "hosted app server rpc client cleanup",
      );
    }
    if (
      source.includes("72216192") &&
      source.includes("enable_i18n") &&
      source.includes("locale_source") &&
      source.includes(".localeOverride")
    ) {
      // 在首次渲染前确定中文。后续注入仍保存语言覆盖值，
      // 但首次路由可能已选择并缓存英语消息。
      patched = replaceUniqueRendererGate(
        patched,
        [{
          pattern: /let ([$A-Z_a-z][$\w]*)=([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)=([$A-Z_a-z][$\w]*)\?\.get\("locale_source","IDE"\),([$A-Z_a-z][$\w]*=([$A-Z_a-z][$\w]*)\?\.ideLocale,[$A-Z_a-z][$\w]*=\6\?\.systemLocale,[$A-Z_a-z][$\w]*=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(([$A-Z_a-z][$\w]*)\))/g,
          replacement: (_match, enabled, _gate, localeSource, _config, resolution, _data, override) =>
            `${override}="zh-CN";let ${enabled}=(globalThis.__CODEY_DEFAULT_CHINESE_LOCALE_RENDERER_PATCH__=!0),${localeSource}="SYSTEM",${resolution}`,
        }, {
          pattern: /let\s+([$A-Z_a-z][$\w]*)\s*=\s*([$A-Z_a-z][$\w]*)\s*,\s*([$A-Z_a-z][$\w]*)\s*=\s*([$A-Z_a-z][$\w]*)\?\.\s*get\(\s*`locale_source`\s*,\s*`IDE`\s*\)\s*,\s*([$A-Z_a-z][$\w]*)\s*=\s*([$A-Z_a-z][$\w]*)\(\s*([$A-Z_a-z][$\w]*)\.localeOverride\s*\)/g,
          replacement: (_match, enabled, _gate, localeSource, _config, override) =>
            `let ${enabled}=(globalThis.__CODEY_DEFAULT_CHINESE_LOCALE_RENDERER_PATCH__=!0),${localeSource}=\`SYSTEM\`,${override}=\`zh-CN\``,
        }, {
          pattern: /let ([$A-Z_a-z][$\w]*)=([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)=([$A-Z_a-z][$\w]*)\?\.get\(`locale_source`,`IDE`\),([$A-Z_a-z][$\w]*=([$A-Z_a-z][$\w]*)\?\.ideLocale,[$A-Z_a-z][$\w]*=\6\?\.systemLocale,[$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\(([$A-Z_a-z][$\w]*)\))/g,
          replacement: (_match, enabled, _gate, localeSource, _config, resolution, _data, override) =>
            `${override}=\`zh-CN\`;let ${enabled}=(globalThis.__CODEY_DEFAULT_CHINESE_LOCALE_RENDERER_PATCH__=!0),${localeSource}=\`SYSTEM\`,${resolution}`,
        }],
        undefined,
        "default Chinese locale",
      );
    }
    if (
      source.includes("maybe_resume_owner_discovery_failed")
      && source.includes("followExistingOwner")
      && source.includes(".clientCoordination.findThreadOwner")
    ) {
      // 所有者发现用于复用其他窗口的消息流；只合并尚未完成的重复查询。
      // 已完成的结果可能随所有者断开而过期，每次恢复都重新确认。
      // 查询只等待一个短窗口，随后允许本地恢复。
      patched = replaceUniqueRendererGate(
        patched,
        /await\s+([$A-Z_a-z][$\w]*)\.clientCoordination\.findThreadOwner\(\{\s*hostId\s*:\s*([$A-Z_a-z][$\w]*)\s*,\s*conversationId\s*:\s*([$A-Z_a-z][$\w]*)\s*\}\)/g,
        (_match, coordinationName, hostIdName, conversationIdName) =>
          threadOwnerDiscoveryExpression(
            coordinationName,
            hostIdName,
            conversationIdName,
          ),
        "thread owner discovery coalescing",
      );
    }
    if (
      !source.includes("codeyReconcileCompletedConversation")
      && (source.includes("getHasInProgressLocalConversation(")
        || (source.includes("inProgress:") && source.includes("activeTurnId:")))
      && source.includes("inactiveThreadUnsubscriber.clearConversationStreamOwnership")
      && (source.includes("getConversationStreamRevision(")
        || (source.includes("hasLocalHistorySubscription(") && source.includes("getThreadExecutionState(")))
    ) {
      // 渲染器可能漏掉完成通知，仍保留进行中的轮次和消息流角色。
      // 两次核对服务端状态，排除并发修订、未确认的提交和跟随窗口，再沿重连路径恢复分页历史。
      // 新版移除了本地会话遍历入口，复用执行状态中的进行中判定。
      patched = replaceUniqueRendererGate(
        patched,
        source.includes("getHasInProgressLocalConversation(")
          ? /getHasInProgressLocalConversation\(\{exceptConversationId:([$A-Z_a-z][$\w]*)\}=\{\}\)\{for\(let ([$A-Z_a-z][$\w]*) of this\.threadStore\.getRecentConversationIds\(\)\)\{if\(\2===\1\)continue;let ([$A-Z_a-z][$\w]*)=this\.conversations\.get\(\2\);if\((?:\3!=null|null!=\3)&&([$A-Z_a-z][$\w]*)\(\3\)\)return!0\}return!1\}/g
          : /getThreadExecutionState\(([$\w]+),[$\w]+\)\{[^{}]{0,100}?let ([$\w]+)=this\.getConversation\(\1\);(?:[^{}]{0,250}?\{originator:\2\.originator,inProgress:(?<predicate>[$\w]+)\(\2\),activeTurnId:|return [$\w]+\.[$\w]+\(\2,null==[$\w]+\?null:[$\w]+\.[$\w]+\(\2,[$\w]+,this\.history\.turnMergePolicy\),this\.history\.turnMergePolicy\)\})/g,
        (match, ...args) => {
          // 26.1218 把进行中判定移入独立模块，管理器只能通过执行状态读取它。
          const predicate = typeof args.at(-1) === "object" ? args.at(-1).predicate : args[3];
          const inProgress = predicate
            ? `${predicate}(__codeyConversation)`
            : "this.getThreadExecutionState(__codeyId)?.inProgress===!0";
          // Codex 26.1117 删除了跟随者角色和流修订号：本窗口挂着历史流才算拥有者，
          // 修订号改为进行中轮次的编号，没有编号时不核对。
          const roleStream = source.includes("getConversationStreamRevision(");
          const owned = roleStream
            ? "this.getStreamRole(__codeyId)?.role!==`follower`"
            : "this.hasLocalHistorySubscription(__codeyId)===!0";
          const revision = roleStream
            ? "this.getConversationStreamRevision(__codeyId)"
            : "(this.getThreadExecutionState(__codeyId)?.activeTurnId??null)";
          return `async codeyReconcileCompletedConversation(__codeyParams){let __codeyId=__codeyParams?.conversationId,__codeyRunning=()=>{let __codeyConversation=__codeyId==null?null:this.getConversation(__codeyId);return __codeyConversation!=null&&__codeyConversation.unconfirmedTurnSubmissions?.some(e=>e.terminal!==!0)!==!0&&${inProgress}&&${owned}};if(!__codeyRunning())return!1;let __codeyRevision=${revision};${roleStream ? "" : "if(__codeyRevision==null)return!1;"}let __codeyReadStatus=async()=>{let __codeyResponse=await this.sendRequest(\`thread/read\`,{threadId:__codeyId,includeTurns:!1}),__codeyStatus=__codeyResponse?.thread?.status;return typeof __codeyStatus===\`string\`?__codeyStatus:__codeyStatus?.type},__codeyStatus=await __codeyReadStatus();if(__codeyStatus!==\`idle\`&&__codeyStatus!==\`systemError\`&&__codeyStatus!==\`error\`)return!1;await new Promise(__codeyResolve=>setTimeout(__codeyResolve,250));if(await __codeyReadStatus()!==__codeyStatus||${revision}!==__codeyRevision||!__codeyRunning())return!1;let __codeyCwd=this.getConversation(__codeyId)?.cwd;this.inactiveThreadUnsubscriber.clearConversationStreamOwnership(__codeyId);this.updateConversationState(__codeyId,__codeyState=>{__codeyState.resumeState=\`needs_resume\`},!1);await this.resumeConversation({...__codeyParams,workspaceRoots:__codeyParams.workspaceRoots?.length?__codeyParams.workspaceRoots:__codeyCwd?[__codeyCwd]:[\`/\`]});let __codeyConversation=this.getConversation(__codeyId);return __codeyConversation!=null&&!(${inProgress})}${match}`;
        },
        "completed thread reconciliation",
      );
    }
    if (source.includes('"amazonBedrock"!==') && source.includes("availableAccessPrograms?.cyber")
      && source.includes("useHiddenModels:")) {
      patched = replaceMarkedRendererGate(
        patched,
        /(\?)([$A-Z_a-z][$\w]*)\.has\(([$A-Z_a-z][$\w]*)\.model\)(\|\|"apikey"===)/g,
        (_match, question, allowlist, model, rest) => `${question}(${allowlist}.has(${model}.model)||!${model}.hidden)${rest}`,
        "model allowlist",
      );
      patched = replaceMarkedRendererGate(
        patched,
        /(&&)("amazonBedrock"!==)([$A-Z_a-z][$\w]*)(\?)/g,
        (_match, and, _comparison, auth, question) => `${and}"chatgpt"===${auth}${question}`,
        "model visibility",
      );
      nativeCustomProviderModelAccess = true;
    }
    if (
      source.includes("useHiddenModels:") &&
      source.includes("availableModels:") &&
      source.includes("includeUltraReasoningEffort") &&
      source.includes("amazonBedrock")
    ) {
      // 新版 Codex 已为自定义提供方跳过原生白名单并使用模型可见性。
      // 识别这一兼容形式，避免误报。
      nativeCustomProviderModelAccess ||=
        rendererHasNativeCustomProviderModelAccess(source) || (
          !source.includes("availableAccessPrograms?.cyber")
          && /select:\(\{data:[^}]+\}\)=>\(\{\.\.\.\(0,[$\w]+\.[$\w]+\)\(\{additionalAvailableModels:/.test(source)
          && /models:[^;{}]{1,200},useHiddenModels:[$\w]+\.useHiddenModels\}\)/.test(source)
        );
      if (!nativeCustomProviderModelAccess) {
        patched = replaceMarkedRendererGate(
          patched,
          /if\s*\(\s*\(*\s*(?:[$A-Z_a-z][$\w]*\s*(?:\?\.|\.)\s*has\(\s*[$A-Z_a-z][$\w]*\.model\s*\)\s*(?:===\s*!0)?\s*\|\|\s*)?\(?\s*([$A-Z_a-z][$\w]*)\s*\?\s*([$A-Z_a-z][$\w]*)\.has\(\s*([$A-Z_a-z][$\w]*)\.model\s*\)\s*:\s*(?:!\s*\3\.hidden|\3\.hidden\s*!==\s*!0|\3\.hidden\s*===\s*!1)\s*\)?\s*\)*\s*\)/g,
          (_match, useAllowlistName, allowlistName, modelName) =>
            `if(${useAllowlistName}?(${allowlistName}.has(${modelName}.model)||!${modelName}.hidden):!${modelName}.hidden)`,
          "model allowlist",
        );
      }
    }
    if (
      source.includes("useHiddenModels:") &&
      source.includes("includeUltraReasoningEffort") &&
      source.includes("amazonBedrock") &&
      !nativeCustomProviderModelAccess
    ) {
      patched = replaceMarkedRendererGate(
        patched,
        /(\b[$A-Z_a-z][$\w]*\s*=\s*\(?\s*[$A-Z_a-z][$\w]*(?:\s*(?:\?\.|\.)\s*[$A-Z_a-z][$\w]*)?\s*\)?\s*&&\s*)\(?\s*([$A-Z_a-z][$\w]*(?:\s*(?:\?\.|\.)\s*[$A-Z_a-z][$\w]*)?)\s*(?:!==|!=)\s*(["'`])amazonBedrock\3\s*\)?/g,
        (_match, visibilityPrefix, authMethodExpression) =>
          `${visibilityPrefix}${authMethodExpression}=== \`chatgpt\``,
        "model visibility",
      );
    }
    if (
      source.includes("includeUltraReasoningEffort:") &&
      (source.includes("modelCatalogPath:") || source.includes("teamCatalog:")) &&
      source.includes("1186680773") &&
      (source.includes("isCustomModelProvider:") || (source.includes("teamCatalog:") && source.includes("model_catalog_json")))
    ) {
      // 第三方 provider 按模型目录显示 Ultra，保留调用方和用户的思考强度设置。
      // 宿主服务资源模块只把同一开关作为参数传入，没有模型目录查询，不在此改写。
      patched = replaceMarkedRendererGate(
        patched,
        [{
          pattern: /(?<prefix>\(\{[^{}]*\bincludeUltraReasoningEffort\s*:\s*(?<ultra>[$A-Z_a-z][$\w]*)(?:=!0)?[^{}]*\}\s*,\s*\{[^{}]*\bget\s*:\s*(?<get>[$A-Z_a-z][$\w]*)[^{}]*\}\)\s*=>\s*\{[\s\S]{0,2400}?\.sendRequest\(\s*["'`]model\/list["'`]\s*,\s*\{modelProvider:(?<prov>[$A-Z_a-z][$\w]*),[\s\S]{0,900}?\bautoModesEnabled:![$\w.]+\([$\w]+\)&&!(?<customCfg>[$A-Z_a-z][$\w]*),[\s\S]{0,260}?\bincludeUltraReasoningEffort\s*:\s*\k<ultra>\s*&&\s*)(?<gate>\k<get>\(\s*[$A-Z_a-z][$\w]*(?:\.[$A-Z_a-z][$\w]*)?\s*,\s*(?<quote>["'`])1186680773\k<quote>\s*\))/g,
          replacement: (...args) => {
            const { prefix, prov, customCfg, gate } = args.at(-1);
            return `${prefix}(null!=${prov}||${customCfg}||${gate})/*codey-third-party-ultra*/`;
          },
        }, {
          pattern: /(?<prefix>\(\{[^{}]*\bincludeUltraReasoningEffort\s*:\s*(?<ultra>[$A-Z_a-z][$\w]*)(?:=!0)?[^{}]*\}\s*,\s*\{[^{}]*\bget\s*:\s*(?<get>[$A-Z_a-z][$\w]*)[^{}]*\}\)\s*=>\s*\{[\s\S]{0,900}?,(?<customCfg>[$A-Z_a-z][$\w]*)=null==(?<prov>[$A-Z_a-z][$\w]*)&&\(0,[$A-Z_a-z][$\w]*\.cc\)\([$A-Z_a-z][$\w]*\),[\s\S]{0,900}?\b(?<flag>[$A-Z_a-z][$\w]*)\s*=\s*\k<ultra>\s*&&\s*)(?<gate>\k<get>\(\s*[$A-Z_a-z][$\w]*(?:\.[$A-Z_a-z][$\w]*)?\s*,\s*(?<quote>["'`])1186680773\k<quote>\s*\))(?=[\s\S]{0,2200}?\bincludeUltraReasoningEffort\s*:\s*\k<flag>\b)/g,
          replacement: (...args) => {
            const { prefix, prov, customCfg, gate } = args.at(-1);
            return `${prefix}(null!=${prov}||${customCfg}||${gate})`;
          },
        }, {
          pattern: /(\(\{[^{}]*\bincludeUltraReasoningEffort\s*:\s*([$A-Z_a-z][$\w]*)[^{}]*\bisCustomModelProvider\s*:\s*([$A-Z_a-z][$\w]*)[^{}]*\}\s*,\s*\{[^{}]*\bget\s*:\s*([$A-Z_a-z][$\w]*)[^{}]*\}\)\s*=>\s*\{[^{}]*\b[$A-Z_a-z][$\w]*\s*=\s*\2\s*&&\s*)(\4\(\s*[$A-Z_a-z][$\w]*(?:\.[$A-Z_a-z][$\w]*)?\s*,\s*(["'`])1186680773\6\s*\))/g,
          replacement: (_match, prefix, _includeUltra, customProvider, _get, gate) =>
            `${prefix}(${customProvider}||${gate})`,
        }, {
          // Codex 26.1103 从配置推导自定义提供方，并在门控之前声明；只认传给 select 的同一变量。
          pattern: /(\(\{[^{}]*\bincludeUltraReasoningEffort\s*:\s*([$A-Z_a-z][$\w]*)(?:\s*=\s*![01])?[^{}]*\}\s*,\s*\{[^{}]*\bget\s*:\s*([$A-Z_a-z][$\w]*)[^{}]*\}\)\s*=>\s*\{[\s\S]{0,1500}?[,;{]\s*([$A-Z_a-z][$\w]*)\s*=(?!=)[\s\S]{0,1500}?[,;{]\s*([$A-Z_a-z][$\w]*)\s*=\s*\2\s*&&\s*)(\3\(\s*[$A-Z_a-z][$\w]*(?:\.[$A-Z_a-z][$\w]*)?\s*,\s*(["'`])1186680773\7\s*\))(?=[\s\S]{0,2000}?\bincludeUltraReasoningEffort\s*:\s*\5\s*,\s*isCustomModelProvider\s*:\s*\4\b)/g,
          replacement: (_match, prefix, _includeUltra, _get, customProvider, _result, gate) =>
            `${prefix}(${customProvider}||${gate})`,
        }],
        undefined,
        "third-party Ultra reasoning",
      );
    }
    if (
      source.includes("supportsIndependentSpeedModes") &&
      source.includes("ultrafast_mode") &&
      !source.includes("/*codey-service-tier-access*/") &&
      !/fast_mode:([$\w]+),ultrafast_mode:\1[,}]/.test(source)
    ) {
      // 空权限允许模型提供的速度档；非空权限仍按原生账号要求判断。
      patched = replaceUniqueRendererGate(
        patched,
        /if\s*\(\s*(?:([$A-Z_a-z][$\w]*)\s*==\s*null|null\s*==\s*([$A-Z_a-z][$\w]*))\s*\)\s*return\s*![01]\s*;\s*let\s+([$A-Z_a-z][$\w]*)\s*=\s*[$A-Z_a-z][$\w]*\(\s*([$A-Z_a-z][$\w]*)\s*\)\s*;\s*return\s*(?:\4\s*===\s*[`"]flex[`"]|[`"]flex[`"]\s*===\s*\4)\s*\|\|\s*(?:\1|\2)\[\s*\3\s*\?\?\s*[`"]fast[`"]\s*\]/g,
        (match) => match.replace(/return\s*!1/, source.includes('"default-service-tier"')
          ? "return/*codey-service-tier-access*/!0!==arguments[2]" : "return!0"),
        "service tier access",
      );
    }
    if (source.includes(".tierUnavailable(")
      && source.includes(".serviceTiers?.find(")
      && !source.includes("/*codey-thread-speed*/")) {
      // 线程工具对比真实权限与关闭单个档位的权限，两次都沿用原生判断。
      const rewriteThreadSpeedComparison = (_, prefix, _item, _module, call, actual, disabled) =>
        `${prefix}/*codey-thread-speed*/${call}${actual},!0)&&!${call}${disabled},!0)`;
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(\.serviceTiers\?\.find\(([$A-Z_a-z][$\w]*)=>([$A-Z_a-z][$\w]*)\.[$A-Z_a-z][$\w]*\(\2\.id,\2\.name\)===[$A-Z_a-z][$\w]*&&)(\3\.[$A-Z_a-z][$\w]*\(\2\.id,)([$A-Z_a-z][$\w]*)\)&&!\4([$A-Z_a-z][$\w]*)\)(?=\))/g,
            replacement: rewriteThreadSpeedComparison,
          },
          {
            pattern: /(\.serviceTiers\?\.find\(([$A-Z_a-z][$\w]*)=>\(0,([$A-Z_a-z][$\w]*)\.[$A-Z_a-z][$\w]*\)\(\2\.id,\2\.name\)===[$A-Z_a-z][$\w]*&&)(\(0,\3\.[$A-Z_a-z][$\w]*\)\(\2\.id,)([$A-Z_a-z][$\w]*)\)&&!\4([$A-Z_a-z][$\w]*)\)(?=\))/g,
            replacement: rewriteThreadSpeedComparison,
          },
        ],
        null,
        "thread speed comparison",
      );
    }
    if (/=\{serviceTierAccess:[$A-Z_a-z][$\w]*,isLoading:/.test(source)
      && (source.includes("isPending:") || /&&![$\w]+&&(?:null!=|[$\w]+!=null)/.test(source))) {
      // 仅为空权限补充可见性，保留账号明确拒绝的速度档和重试状态。
      const policy = /(\b[$A-Z_a-z][$\w]*=)[$A-Z_a-z][$\w]*&&!([$A-Z_a-z][$\w]*)&&null!=([$A-Z_a-z][$\w]*)\?(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(\3\):null(?=(?:(?!\}function\b)[\s\S]){0,600}?=\{serviceTierAccess:[$A-Z_a-z][$\w]*,isLoading:\2[,}])/g;
      patched = replaceMarkedRendererGate(
        patched,
        policy.test(patched) ? policy :
          /(\b([$A-Z_a-z][$\w]*)=)[$A-Z_a-z][$\w]*&&![$A-Z_a-z][$\w]*&&(?:[$A-Z_a-z][$\w]*!=null|null!=[$A-Z_a-z][$\w]*)\?(?:[$A-Z_a-z][$\w]*|\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\))\([$A-Z_a-z][$\w]*\):null(?=[^;]{0,200};let [$A-Z_a-z][$\w]*=\2(?:,[$A-Z_a-z][$\w]*)?;return[^;]{0,200}?\{serviceTierAccess:)/g,
        (match, assignment) => `${assignment}(${match.slice(assignment.length)})??{fast:!0,ultrafast:!0}`,
        "service tier access state",
      );
    }
    if (source.includes("Failed to read service tier for request")
      && source.includes("return{serviceTier:") && source.includes(".E(null,")) {
      // 新版返回档位与模型列表。显式选择和配置值也走原生的提供方查询，用同一模型校验档位。
      patched = replaceMarkedRendererGate(
        patched,
        /let (?<access>[$\w]+)=await (?<policy>[$\w]+\.[$\w]+\([$\w]+,[$\w]+\));if\(null==\k<access>\)return\{serviceTier:null\};let (?<tier>[$\w]+)=(?<selection>[$\w]+\?\?(?<api>[$\w]+)\.q\([^;]+\));if\(null!=\k<tier>\)return\{serviceTier:\k<api>\.E\(null,\k<tier>,\k<access>\)\};(?<configRead>let\{config:[$\w]+\}=await [^;]{1,220};)if\(null!=(?<config>[$\w]+)\.service_tier\)return\{serviceTier:\k<api>\.E\(null,\k<config>\.service_tier,\k<access>\)\};(?<lookup>let (?<models>[$\w]+)=await async function\([$\w,]+\)\{[^;]{0,200}?"model\/list"[\s\S]{1,320}?"Failed to read service tier model"[^;]{1,120};return\}\}\([$\w,]+\),[$\w]+=(?<model>[$\w]+)\?\?\k<config>\.model,(?<selected>[$\w]+)=\k<models>\?\.find\([^;]{1,120}\);)return\{serviceTier:\k<api>\.E\(\k<selected>,null,\k<access>\),models:\k<models>\}/g,
        (...args) => {
          const { access, policy, tier, selection, api, configRead, config, lookup, model, selected, models } = args.at(-1);
          return `let ${access}=await ${policy},${tier}=${selection},__codeyModel=${model};`
            + `if(null==${tier}||null==__codeyModel){${configRead}${tier}??=${config}.service_tier,__codeyModel??=${config}.model}`
            + lookup.replace(`${model}??${config}.model`, "__codeyModel")
            + `return{serviceTier:${api}.D(${selected},${api}.E(${selected},${tier},${access})),models:${models}}`;
        },
        "service tier request model validation",
      );
    } else if (source.includes("Failed to read service tier for request")
      && !source.includes("/*codey:service tier request model validation*/")
      && !source.includes("const __codeyRequestTier=async(")) {
      // 原生请求解析器不校验显式档位；复用同一模块的模型查询和原生档位解析。
      patched = replaceUniqueRendererGate(
        patched,
        /async function(?: ([$A-Z_a-z][$\w]*))?\(([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)(?:,(?<provider>[$A-Z_a-z][$\w]*))?\)\{try\{(?<body>[^}]{0,500}[\s\S]{0,1000}?return\(0,(?<tiers>[$A-Z_a-z][$\w]*)\.E_\)\(await (?:(?<models>[$A-Z_a-z][$\w]*)|(?<inlineModels>async function\([$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*(?:,[$A-Z_a-z][$\w]*)?\)\{try\{[\s\S]{0,600}?"Failed to read service tier model"[\s\S]{0,120}?,null\}\}))\(\2,\3,\4\?\?(?<config>[$A-Z_a-z][$\w]*)\.model(?:,\k<provider>)?\),\k<config>\.service_tier,[$A-Z_a-z][$\w]*\))\}catch\(([$A-Z_a-z][$\w]*)\)\{return ([\s\S]{0,180}?"Failed to read service tier for request"[\s\S]{0,100}?),null\}\}/g,
        (match, name, scope, host, model, tier, ...rest) => {
          const { body, tiers, models, inlineModels, config, provider } = rest.at(-1);
          // Codex 26.1103 把模型查询内联成立即调用的函数；提到同一 try 块开头以便复用。
          const lookup = models ?? "__codeyModels";
          // Codex 26.1117 按模型提供方查询模型列表，解析器和模型查询各多一个参数。
          const providerArg = provider ? `,${provider}` : "";
          const checked = (inlineModels ? body.replace(inlineModels, lookup) : body)
            .replaceAll(`return(0,${tiers}.E_)(`, "return await __codeyRequestTier(")
            .replace(`__codeyRequestTier(null,${config}.service_tier,`, `__codeyRequestTier(await ${lookup}(${scope},${host},${model}??${config}.model${providerArg}),${config}.service_tier,`);
          const validate = `${inlineModels ? `const __codeyModels=${inlineModels};` : ""}const __codeyRequestTier=async(m,t,a)=>{let v=(0,${tiers}.E_)(m,t,a);return v==null?null:(0,${tiers}.DS)(m??await ${lookup}(${scope},${host},${model}${providerArg}),v)};`;
          return match.replace(body, validate + checked);
        },
        "service tier request model validation",
      );
    }
    if (
      (source.includes("composer.intelligenceDropdown.model.title") || source.includes("composer.intelligenceDropdown.tooltip")) &&
      source.includes("modelPickerTriggerConfig:") &&
      source.includes("selectedServiceTierIconKind:")
    ) {
      // 所有线路和模型使用新版入口，兼容新版缓存入口配置及移除旧字段的结构。
      patched = replaceMarkedRendererGate(
        patched,
        [
          {
            pattern: /(\b([$A-Z_a-z][$\w]*)\s*=\s*)[$A-Z_a-z][$\w]*\s*&&\s*!\s*([$A-Z_a-z][$\w]*)(?=\s*[,;][\s\S]{0,20000}?modelPickerTriggerConfig\s*:\s*\2\s*\?)/g,
            replacement: (
              _match,
              assignment,
              _triggerConfigName,
              hideLabelName,
            ) => `${assignment}!${hideLabelName}`,
          },
          {
            pattern: /(\b([$A-Z_a-z][$\w]*)\s*=\s*)[$A-Z_a-z][$\w]*\s*&&\s*!\s*([$A-Z_a-z][$\w]*)(?=\s*[,;][\s\S]{0,24000}?\b([$A-Z_a-z][$\w]*)\s*=\s*\2\s*\?\s*\{[\s\S]{0,2048}?selectedServiceTierIconKind\s*:[\s\S]{0,8192}?modelPickerTriggerConfig\s*:\s*\4\b)/g,
            replacement: (
              _match,
              assignment,
              _triggerConfigName,
              hideLabelName,
            ) => `${assignment}!${hideLabelName}`,
          },
        ],
        undefined,
        "fast model trigger availability",
      );
    }
    if (source.includes("composer.intelligenceDropdown.model.title")
      && source.includes("modelPickerTriggerConfig:") && source.includes("selectedServiceTierIconKind:")) {
      // 保留旧版入口的 Fast 标识；新版原生入口只检查配置是否存在。
      patched = replaceUniqueRendererGate(
        patched,
        /(modelPickerTriggerConfig\s*:\s*([$A-Z_a-z][$\w]*)\s*[,}][\s\S]{0,2048}?selectedServiceTierIconKind\s*:[\s\S]{0,12288}?)if\s*\(\s*[$A-Z_a-z][$\w]*\s*&&\s*\2\s*!=\s*null\s*\)|if\s*\(\s*[$A-Z_a-z][$\w]*\s*&&\s*modelPickerTriggerConfig\s*!=\s*null\s*\)/g,
        (_match, aliasedPrefix, triggerConfigName) =>
          aliasedPrefix == null
            ? "if(modelPickerTriggerConfig!=null)"
            : `${aliasedPrefix}if(${triggerConfigName}!=null)`,
        "fast model trigger fallback",
      );
    }
    if (source.includes("renderer_workload_snapshot") && (source.includes("collectFeedbackWorkloadSummary")
      || source.includes(".collectAppStateSnapshot("))
      && !source.includes("/*codey-heartbeat-snapshot-skip*/")) {
      patched = replaceUniqueRendererGate(
        patched,
        source.includes("async collect(") ? [{
          pattern: /async collect\(([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)\)\{(?=[\s\S]{0,1600}?\.collectAppStateSnapshot\(\1,\2\)[\s\S]{0,900}?"renderer_workload_snapshot")/g,
          replacement: (_match, hostArg, reasonArg) =>
            `async collect(${hostArg},${reasonArg}){/*codey-heartbeat-snapshot-skip*/if("heartbeat"===${reasonArg})return{fields:null,workRoute:null,breadcrumbId:""};`,
        }] : [{
          pattern: /(if\()(?=null!=[$\w]+&&null!=[$\w]+\)\{let\[[$\w]+,\{collectFeedbackWorkloadSummary:[$\w]+\},[$\w]+\]=await Promise\.all\(\[[$\w]+\.collectAppStateSnapshot\([$\w]+,([$\w]+)\))/g,
          replacement: (_match, prefix, reason) => `${prefix}/*codey-heartbeat-snapshot-skip*/"heartbeat"!==${reason}&&`,
        }],
        null,
        "app state heartbeat snapshot",
      );
    }
    if (source.includes("electron-app-state-snapshot-request")
      && !source.includes("/*codey-heartbeat-snapshot-skip*/")
      && /case[`"]electron-app-state-snapshot-request[`"]:/.test(source)) {
      // 跳过周期心跳快照，保留卡顿等诊断触发的响应。
      patched = replaceUniqueRendererGate(
        patched,
        /(case[`"]electron-app-state-snapshot-request[`"]:\{)(?=[\s\S]{0,2000}?collectAppStateSnapshot\(([$A-Z_a-z][$\w]*)\.hostId,\2\.reason\)[\s\S]{0,2000}?dispatchMessage\([`"]electron-app-state-snapshot-response[`"][^;]{0,400};break((?: [$A-Z_a-z][$\w]*)?)\})/g,
        (_match, prefix, messageName, label) =>
          `${prefix}/*codey-heartbeat-snapshot-skip*/if(${messageName}.reason===\`heartbeat\`)break${label};`,
        "app state heartbeat snapshot",
      );
    }
    if (
      source.includes("activeInteractions=new Map") &&
      source.includes("beginCpuSampling") &&
      (/ensureHeartbeat\(\)\{(?:this\.heartbeatTimer\?\?=|null==this\.heartbeatTimer&&\(this\.heartbeatTimer=)setInterval/.test(source) || source.includes("this.heartbeatTimer=setInterval("))
    ) {
      // Codey 启动时已关闭分析；保留交互生命周期，
      // 去掉会被丢弃的处理器采样和每秒心跳。
      patched = replaceUniqueRendererGate(
        patched,
        /cpuSampling:(?:[$A-Z_a-z][$\w]*===[`"]dropped[`"]|[`"]dropped[`"]===[$A-Z_a-z][$\w]*)\|\|(?:[$A-Z_a-z][$\w]*\.backfilled===!0|!0===[$A-Z_a-z][$\w]*\.backfilled)\?null:this\.beginCpuSampling\(\)/g,
        "cpuSampling:null",
        "interaction CPU sampling",
      );
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /updateHeartbeat\([$A-Z_a-z][$\w]*\)\{[^}]*?null==this\.heartbeatTimer&&\(this\.heartbeatTimer=setInterval\(\(\)=>\{let ([$A-Z_a-z][$\w]*)=this\.now\(\),([$A-Z_a-z][$\w]*)=this\.wallNow\(\);for\(let ([$A-Z_a-z][$\w]*) of this\.activeInteractions\.values\(\)\)this\.recordHeartbeat\(\3,\1,\2\)\},[$\w.]+\)\)\}/g,
            replacement: "updateHeartbeat(){}",
          },
          {
            pattern: /ensureHeartbeat\(\)\{(?:this\.heartbeatTimer\?\?=setInterval\(\(\)=>\{let ([$A-Z_a-z][$\w]*)=this\.now\(\),([$A-Z_a-z][$\w]*)=this\.wallNow\(\);for\(let ([$A-Z_a-z][$\w]*) of this\.activeInteractions\.values\(\)\)this\.recordHeartbeat\(\3,\1,\2\)\},[$A-Z_a-z][$\w]*\)|null==this\.heartbeatTimer&&\(this\.heartbeatTimer=setInterval\(\(\)=>\{let ([$A-Z_a-z][$\w]*)=this\.now\(\),([$A-Z_a-z][$\w]*)=this\.wallNow\(\);for\(let ([$A-Z_a-z][$\w]*) of this\.activeInteractions\.values\(\)\)this\.recordHeartbeat\(\6,\4,\5\)\},[$\w.]+\)\))\}/g,
            replacement: "ensureHeartbeat(){}",
          },
        ],
        null,
        "interaction heartbeat",
      );
    }
    if (
      !source.includes("/*codey-breadcrumb-subpixel-guard*/")
      && source.includes("review.fileSource.breadcrumb.ariaLabel")
      && source.includes("currentCSSZoom")
      && (source.includes("\"--path-width\"") || source.includes("paddingInlineEnd"))
    ) {
      // 文件预览面包屑增加 0.5px 亚像素溢出容差，并在恢复可见路径段循环之后再计算前导省略号 showRoot，防止 ResizeObserver 振荡死循环（#62669）。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /,(?<collapsed>[$A-Z_a-z][$\w]*)=(?<avail>[$A-Z_a-z][$\w]*)\+\.01<(?<total>[$A-Z_a-z][$\w]*),(?<empty>[$A-Z_a-z][$\w]*)=\k<avail>\+\.01<Math\.min\(\k<total>,(?<rootCol>[$A-Z_a-z][$\w]*)\),(?<sep>[$A-Z_a-z][$\w]*)=\k<collapsed>&&\k<avail>\+\.01>=Math\.min\([$\w]+,\k<rootCol>\)\+[$\w]+(?=,[\s\S]{0,420}?\.style\.getPropertyValue\("--path-width"\))/g,
            replacement: (...args) => {
              const [full] = args;
              const { collapsed, avail, total } = args.at(-1);
              return full.replace(
                `,${collapsed}=${avail}+.01<${total},`,
                `,${collapsed}=/*codey-breadcrumb-subpixel-guard*/${avail}+.5<${total},`,
              );
            },
          },
          {
            pattern: /,(?<overflow>[$A-Z_a-z][$\w]*)=(?<avail>[$A-Z_a-z][$\w]*)\+\.01<(?<total>[$A-Z_a-z][$\w]*)\?(?<widths>[$A-Z_a-z][$\w]*)\.length-1:0,(?<rem>[$A-Z_a-z][$\w]*)=\k<avail>-(?<lastWidth>[$A-Z_a-z][$\w]*)-(?<ellipsisWidth>[$A-Z_a-z][$\w]*),(?<root>[$A-Z_a-z][$\w]*)=\k<overflow>>0&&\k<rem>>=0;(?<loop>for\(;\k<overflow>>0&&\k<rem>>=Math\.min\(\k<widths>\[\k<overflow>-1\],\k<ellipsisWidth>\+[$A-Z_a-z][$\w]*\);\)\k<overflow>-=1,\k<rem>-=\k<widths>\[\k<overflow>\];)(?=let [$A-Z_a-z][$\w]*=\k<widths>\.slice\(\k<overflow>\)\.reduce\([^;]{1,80};[$A-Z_a-z][$\w]*\.style\.getPropertyValue\("--path-width"\))/g,
            replacement: (...args) => {
              const { overflow, avail, total, widths, rem, lastWidth, ellipsisWidth, root, loop } = args.at(-1);
              return `,${overflow}=/*codey-breadcrumb-subpixel-guard*/${avail}+.5<${total}?${widths}.length-1:0,${rem}=${avail}-${lastWidth}-${ellipsisWidth};${loop}let ${root}=${overflow}>0&&${rem}>=0;`;
            },
          },
          {
            pattern: /,(?<overflow>[$A-Z_a-z][$\w]*)=(?<avail>[$A-Z_a-z][$\w]*)<(?<widths>[$A-Z_a-z][$\w]*)\.reduce\((?<sumFn>[$A-Z_a-z][$\w]*|\([^)]*\)=>[^,]+),0\)\?\k<widths>\.length-1:0,(?<rem>[$A-Z_a-z][$\w]*)=\k<avail>-(?<lastWidth>[$A-Z_a-z][$\w]*)-(?<ellipsisWidth>[$A-Z_a-z][$\w]*),(?<root>[$A-Z_a-z][$\w]*)=\k<overflow>>0&&\k<rem>>=0;(?<loop>for\(;\k<overflow>>0&&\k<rem>>=Math\.min\(\k<widths>\[\k<overflow>-1\],\k<ellipsisWidth>\+[$A-Z_a-z][$\w]*\);\)\k<overflow>-=1,\k<rem>-=\k<widths>\[\k<overflow>\];)(?=let [$A-Z_a-z][$\w]*=`\$\{[$A-Z_a-z][$\w]*\/(?:\()?[$A-Z_a-z][$\w]*\.currentCSSZoom)/g,
            replacement: (...args) => {
              const { overflow, avail, widths, sumFn, rem, lastWidth, ellipsisWidth, root, loop } = args.at(-1);
              return `,${overflow}=/*codey-breadcrumb-subpixel-guard*/(${avail}+.5)<${widths}.reduce(${sumFn},0)?${widths}.length-1:0,${rem}=${avail}-${lastWidth}-${ellipsisWidth};${loop}let ${root}=${overflow}>0&&${rem}>=0;`;
            },
          },
        ],
        null,
        "file breadcrumb resize observer guard",
      );
    }
    const hasDiffEligibility = source.includes(".getTurnDiffContext")
      && /\.getTurnDiffContext,[$\w]+=!0,[$\w]+=new Map,/.test(source);
    if (
      !source.includes("/*codey-turn-diff-analytics-skip*/")
      && hasDiffEligibility
      && source.includes("operationSource:\"turn_diff_analytics\"")
      && source.includes("turn-diff-capture-start")
      && source.includes("turn-diff-capture-complete")
      && source.includes("visualizationSnapshot:")
    ) {
      // 在遥测入口关闭采集，避免查询会话、保存 Git 快照和扫描可视化文件。手动审查使用独立流程（#54955）。
      patched = replaceUniqueRendererGate(
        patched,
        [{
          pattern: /(\.getTurnDiffContext,(?<active>[$\w]+)=!0,[$\w]+=new Map,[$\w]+=[$\w]+=>)\k<active>(?=&&[$\w]+\(\)&&"last-turn-only"!==[^;]{1,140},[\s\S]{1,600}?method:"turn-diff-capture-complete",params:\{[^{}]*operationSource:"turn_diff_analytics")/g,
          replacement: (_match, head) => `${head}/*codey-turn-diff-analytics-skip*/!1`,
        }, {
          pattern: /(\.getTurnDiffContext,(?<active>[$\w]+)=!0,[$\w]+=new Map,[^;{}]{0,120}?=\(\)=>\{if\()!\k<active>(?=\|\|![$\w]+\(\)\|\|"last-turn-only"===[^;]{1,100}return null;let [$\w]+=[^;]{1,120},"turn_diff"\);[^{}]{1,140}\},[\s\S]{1,600}?method:"turn-diff-capture-complete",params:\{[^{}]*operationSource:"turn_diff_analytics")/g,
          replacement: (_match, head) => `${head}/*codey-turn-diff-analytics-skip*/!0`,
        }],
        null,
        "turn diff analytics eligibility",
      );
    }
    if (
      !hasDiffEligibility && !source.includes("/*codey-turn-diff-analytics-skip*/")
      && source.includes("operationSource:\"turn_diff_analytics\"")
      && source.includes("turn-diff-capture-start")
      && source.includes("turn-diff-capture-complete")
      && source.includes("visualizationSnapshot:")
    ) {
      // 跳过遥测启动时的 Git 快照和可视化文件扫描，保留手动审阅。
      patched = replaceUniqueRendererGate(
        patched,
        /capture:async function\([$\w,]+\)\{try\{return await (?:\(0,[$\w]+\.[$\w]+\)|[$\w]+\.[$\w]+)\("git"\)\.request\(\{method:"turn-diff-capture-start",params:\{[^{}]*operationSource:"turn_diff_analytics"[^{}]*\}\}\)\}catch\([$\w]+\)\{return [$\w.]+\("Failed to start turn diff analytics capture",[\s\S]{0,160}?,null\}\}\([^;]{0,200}?\),visualizationSnapshot:\(async function\([$\w,]+\)\{[\s\S]{0,2600}?"Failed to start visualization turn diff snapshot",\{safe:\{\},sensitive:\{error:[$\w]+\}\}\),null\)\)/g,
        "capture:/*codey-turn-diff-analytics-skip*/Promise.resolve(null),visualizationSnapshot:Promise.resolve(null)",
        "turn diff analytics start capture",
      );
    }
    if (
      !source.includes("/*codey-turn-diff-complete-skip*/")
      && !hasDiffEligibility
      && source.includes("operationSource:\"turn_diff_analytics\"")
      && source.includes("turn-diff-capture-start")
      && source.includes("turn-diff-capture-complete")
      && source.includes("visualizationSnapshot:")
    ) {
      // 遥测停用后，完成阶段也跳过快照对比。
      patched = replaceUniqueRendererGate(
        patched,
        /((?:let|,)\[(?<diffResult>[$A-Z_a-z][$\w]*),[$A-Z_a-z][$\w]*\]=await Promise\.all\(\[)(?:\(0,[$\w]+\.[$\w]+\)|[$\w]+\.[$\w]+)\("git"\)\.request\(\{method:"turn-diff-capture-complete",params:\{[^{}]*operationSource:"turn_diff_analytics"[^{}]*\}\}\),null==[$A-Z_a-z][$\w]*\|\|![$A-Z_a-z][$\w]*\(\)\?null:\(async function\([$\w,=]+\)\{[\s\S]{0,2600}?"Failed to complete visualization turn diff snapshot",\{safe:\{\},sensitive:\{error:[$\w]+\}\}\),null\)\)\](\);)/g,
        (...args) => {
          const [, prefix, , suffix] = args;
          const { diffResult } = args.at(-1);
          return `${prefix}/*codey-turn-diff-complete-skip*/Promise.resolve(null),null]${suffix}if(null==${diffResult})return;`;
        },
        "turn diff analytics complete capture",
      );
    }
    if (
      disablePet
      && !source.includes("/*codey-custom-avatars-slim-skip*/")
      && source.includes(".appServices.customAvatars.load()")
      && source.includes("\"custom-avatars\"")
    ) {
      // 宠物精简时跳过自定义头像加载，避免启动时解码大型精灵图。
      patched = replaceUniqueRendererGate(
        patched,
        /(\{queryKey:[$A-Z_a-z][$\w]*,queryFn:\(\)=>)(?<call>[$A-Z_a-z][$\w]*\.appServices\.customAvatars\.load\(\))(?=,enabled:!0,networkMode:"always")/g,
        (_match, prefix) => {
          const emptyAvatars = source.includes(".appServices.customAvatars.loadAvatar(")
            ? "{avatarDirectory:null,avatars:[]}"
            : "[]";
          return `${prefix}/*codey-custom-avatars-slim-skip*/Promise.resolve(${emptyAvatars})`;
        },
        "custom avatars slim short-circuit",
      );
    }
    if (
      !source.includes("/*codey-paste-attachment-threshold*/")
      && source.includes("KO:()=>5e3")
      && source.includes("tR:()=>25e3") && source.includes('I2:()=>"wsl"')
    ) {
      // 将粘贴文本自动转 .txt/.md 附件的阈值从 5,000 字提升至 500,000 字（#25144）。
      patched = replaceUniqueRendererGate(
        patched,
        /\bKO:\(\)=>5e3\b/g,
        "KO:()=>/*codey-paste-attachment-threshold*/5e5",
        "paste attachment character threshold",
      );
    } else if (
      !source.includes("/*codey-paste-attachment-threshold*/")
      && source.includes("huD:()=>5e3")
    ) {
      // 将粘贴文本自动转 .txt/.md 附件的阈值从 5,000 字提升至 500,000 字（#25144）。
      patched = replaceUniqueRendererGate(
        patched,
        /\bhuD:\(\)=>5e3\b/g,
        "huD:()=>/*codey-paste-attachment-threshold*/5e5",
        "paste attachment character threshold",
      );
    } else if (
      !source.includes("/*codey-paste-attachment-threshold*/")
      && source.includes("codex.localEnvironmentConfigPath")
      && source.includes(":()=>501,")
    ) {
      // 将粘贴文本自动转 .txt/.md 附件的阈值从 5,000 字提升至 500,000 字（#25144）。
      patched = replaceUniqueRendererGate(
        patched,
        /(:\(\)=>501,[$A-Z_a-z][$\w]*:\(\)=>[$\w.]+,[$A-Z_a-z][$\w]*:\(\)=>20,(?:[$A-Z_a-z][$\w]*:\(\)=>[$\w]+\.[$\w]+,){1,16}[$A-Z_a-z][$\w]*:\(\)=>)5e3\b(?=,(?:[$A-Z_a-z][$\w]*:\(\)=>[$\w]+\.[$\w]+,){1,6}[$A-Z_a-z][$\w]*:\(\)=>100,)/g,
        (_match, prefix) => `${prefix}/*codey-paste-attachment-threshold*/5e5`,
        "paste attachment character threshold",
      );
    }
    if (
      !patched.includes("/*codey-sidebar-project-label*/")
      && source.includes("\"sidebarElectron.workspaceOptions\"")
      && source.includes("\"sidebarElectron.remoteProjectOptions\"")
      && source.includes("workspaceRootLabels:")
    ) {
      // 多个本地项目共用同一目录或重命名后，侧栏项目菜单与移除/归档确认弹窗若先读按路径索引的
      // workspaceRootLabels 会误显示其他项目名称；改为优先取项目自身 label（#68415）。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<head>"remote"===(?<proj>[$A-Z_a-z][$\w]*)\.projectKind\?\k<proj>\.label\|\|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\(\k<proj>\.path\):)null!=\k<proj>\.path&&(?<labels>[$A-Z_a-z][$\w]*)\[\k<proj>\.path\]\?\.trim\(\)\|\|\k<proj>\.label\|\|\k<proj>\.projectId/g,
        (...args) => {
          const { head, proj, labels } = args.at(-1);
          return `${head}/*codey-sidebar-project-label*/(${proj}.label?.trim()||(null!=${proj}.path?${labels}[${proj}.path]?.trim():void 0)||${proj}.label||${proj}.projectId)`;
        },
        "sidebar project actions label",
        true,
      );
    }
    if (
      !source.includes("/*codey-project-groups-updated-sort*/")
      && source.includes("chatgpt-work-flat-project-sidebar-mode-v2")
      && source.includes("SIDEBAR_PROJECT_THREAD_ORDERS")
      && source.includes("manualThreadIds:")
    ) {
      // 侧边栏切换为按最近更新排序（updated_at）时，同步按组内最新会话时间排列未固定项目组（#31836）。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(?<helperHead>\b(?<helper>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*=>\(function\(\{getRecencyAt:[$A-Z_a-z][$\w]*,items:[$A-Z_a-z][$\w]*,manualThreadIds:[$A-Z_a-z][$\w]*,sortMode:[$A-Z_a-z][$\w]*\}\)[\s\S]{0,240}?\)\(\{getRecencyAt:(?<recency>[$A-Z_a-z][$\w]*),items:[\s\S]{0,1600}?,sortMode:(?<sortMode>[$A-Z_a-z][$\w]*)\}\),(?<outGroups>[$A-Z_a-z][$\w]*)=)(?<groupsExpr>[$A-Z_a-z][$\w]*\.map\((?<item>[$A-Z_a-z][$\w]*)=>\{let (?<sorted>[$A-Z_a-z][$\w]*)=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(\k<item>\.threadKeys,\k<helper>\(\k<item>\)\);return \k<sorted>===\k<item>\.threadKeys\?\k<item>:\{\.\.\.\k<item>,threadKeys:\k<sorted>\}\}\))(?=[,;])/g,
            replacement: (...args) => {
              const { helperHead, recency, sortMode, groupsExpr } = args.at(-1);
              return `${helperHead}((__codeyGroups)=>/*codey-project-groups-updated-sort*/"updated_at"===${sortMode}?__codeyGroups.map((__g,__i)=>({__g,__i,__r:__g.threadKeys.length>0?${recency}(__g.threadKeys[0]):-1/0})).sort((__a,__b)=>__b.__r-__a.__r||__a.__i-__b.__i).map(__e=>__e.__g):__codeyGroups)(${groupsExpr})`;
            },
          },
          {
            pattern: /(?<groupsMap>\b(?<groups>[$A-Z_a-z][$\w]*)=\k<groups>\.map\([$A-Z_a-z][$\w]*=>\{let [$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\(\{getRecencyAt:(?<recency>[$A-Z_a-z][$\w]*),items:[\s\S]{0,320}?,sortMode:(?<sortMode>[$A-Z_a-z][$\w]*)\}\),[$A-Z_a-z][$\w]*=\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)\([$A-Z_a-z][$\w]*\.threadKeys,[$A-Z_a-z][$\w]*\);return [$A-Z_a-z][$\w]*===[$A-Z_a-z][$\w]*\.threadKeys\?[$A-Z_a-z][$\w]*:\{\.\.\.[$A-Z_a-z][$\w]*,threadKeys:[$A-Z_a-z][$\w]*\}\}\))(?=[;,])/g,
            replacement: (...args) => {
              const { groupsMap, groups, recency, sortMode } = args.at(-1);
              return `${groupsMap},/*codey-project-groups-updated-sort*/("updated_at"===${sortMode}&&(${groups}=${groups}.map((__g,__i)=>({__g,__i,__r:__g.threadKeys.length>0?${recency}(__g.threadKeys[0]):-1/0})).sort((__a,__b)=>__b.__r-__a.__r||__a.__i-__b.__i).map(__e=>__e.__g)))`;
            },
          },
        ],
        null,
        "sidebar project groups updated_at sort",
      );
    }
    if (
      !source.includes("/*codey-bluetooth-clock-stopped-guard*/")
      && source.includes("bluetooth_signal_ready")
      && source.includes("hands_free")
      && source.includes("Microphone input ended")
    ) {
      // AirPods 等蓝牙麦克风已持续产出有效非静音 PCM 帧（E>=3）但 CoreAudio 时钟回报 stopped/unavailable 时立即放行，避免 10s 误超时（#63267）。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<head>if\([$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*,(?<ready>[$A-Z_a-z][$\w]*)=!1,null!=[$A-Z_a-z][$\w]*\)\{[\s\S]{0,240}?)(?<stable>[$A-Z_a-z][$\w]*)=(?<prev>[$A-Z_a-z][$\w]*)===(?<curr>[$A-Z_a-z][$\w]*)&&\((?<running>"recognized"|"running")===\k<curr>\|\|"hands_free"===\k<curr>\)(?<mid>;\k<ready>=\k<stable>&&(?<streak>[$A-Z_a-z][$\w]*)>=3\|\|"number"==typeof \k<prev>&&"number"==typeof \k<curr>&&\k<curr>>\k<prev>[\s\S]{0,180}?else \k<ready>=!1\})/g,
        (...args) => {
          const { head, ready, stable, prev, curr, mid, streak, running } = args.at(-1);
          return `${head}${stable}=/*codey-bluetooth-clock-stopped-guard*/${prev}===${curr}&&(null===${curr}||"unavailable"===${curr}||${running}===${curr}||"hands_free"===${curr})${mid}else ${ready}=${streak}>=3;`;
        },
        "bluetooth dictation clock stopped fallback",
      );
    }
    if (
      ((source.includes("codex.upsellBanner.enterprise.warning.title") && source.includes("onDismissImageGenerationLimit:"))
        || (source.includes("providerUsageNotice:") && source.includes("imageGenerationLimit:null,onDismissImageGenerationLimit:null,rateLimit:")))
      && source.includes("canShowUsageBanners:")
      && source.includes("lowerPriorityContent")
    ) {
      // 屏蔽输入框上方的官方额度预警、耗尽升级横幅及伴随弹出的重置购买弹窗，
      // 保留 lowerPriorityContent（安全提示等）与侧栏、设置页的官方额度数据。
      if (!source.includes("/*codey-composer-usage-banner-state*/")) {
        patched = replaceUniqueRendererGate(
          patched,
          /\{canShowUsageBanners:(?:![01]|[$A-Z_a-z][$\w]*),(imageGenerationLimit:null,onDismissImageGenerationLimit:null,rateLimit:)[$A-Z_a-z][$\w]*(,sendBlocked:[$A-Z_a-z][$\w]*\})/g,
          (_match, mid, suffix) =>
            `{/*codey-composer-usage-banner-state*/canShowUsageBanners:!1,${mid}null${suffix}`,
          "composer usage banner state",
        );
      }
      if (!source.includes("/*codey-composer-usage-banner-skip*/")) {
        patched = replaceUniqueRendererGate(
          patched,
          /(?<head>function [$A-Z_a-z][$\w]*\((?<props>[$A-Z_a-z][$\w]*)(?:,[$A-Z_a-z][$\w]*)?\)\{\s*(?:var [$\w,\s]+;\s*)?let\s+[^{;]{0,320}?\{(?=[^}]{0,340}?\bcanShowUsageBanners:(?<canShow>[$A-Z_a-z][$\w]*))(?=[^}]{0,340}?\bimageGenerationLimit:(?<imgLimit>[$A-Z_a-z][$\w]*))(?=[^}]{0,340}?\brateLimit:(?<rateLimit>[$A-Z_a-z][$\w]*))[^};]{1,360}\}=\k<props>[^;]{0,360};)(?=[\s\S]{0,3600}?lowerPriorityContent)/g,
          (...args) => {
            const { head, canShow, imgLimit, rateLimit } = args.at(-1);
            return `${head}/*codey-composer-usage-banner-skip*/${canShow}=!1,${imgLimit}=null,${rateLimit}=null;`;
          },
          "composer usage banner controller",
        );
      }
    }
    if (
      !source.includes("/*codey-lsp-durable-host-skip*/")
      && source.includes("\"lsp-configured-languages\"")
      && source.includes(".configuredLanguageIds(")
      && source.includes("\"login-required\"")
    ) {
      // durable 宿主未连接时跳过 LSP 语言探测且不订阅 disconnectCount$，既阻断未登录/离线重连风暴，又保留已连接云端宿主的语言列表（#65144）。
      const readyQuery = /(?<head>!(?<isDurable>(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*))\([$A-Z_a-z][$\w]*\)&&[$A-Z_a-z][$\w]*\([$\w.]+\.error\$\)\?\.code==="login-required"&&null!=[$A-Z_a-z][$\w]*\([$\w.]+\.appServerVersion\$\)\}\),[$A-Z_a-z][$\w]*=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*,\((?<host>[$A-Z_a-z][$\w]*),\{get:(?<get>[$A-Z_a-z][$\w]*)\}\)=>\{let (?<lspVar>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*\.appServices\?\.lsp,(?<connVar>[$A-Z_a-z][$\w]*)=\k<get>\([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*,\k<host>\)),(?=(?<stateKey>[$A-Z_a-z][$\w]*)=\k<get>\((?<readyAtom>[$A-Z_a-z][$\w]*),\k<host>\)\?\{connected:\k<get>\(\k<connVar>\.revision\$\)\}:\{offline:\k<get>\(\k<connVar>\.disconnectCount\$\)\};return\{queryKey:\["lsp-configured-languages",\k<host>,\k<stateKey>\],queryFn:null==\k<lspVar>\?(?<skipToken>[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*):\(\)=>\k<lspVar>\.configuredLanguageIds\(\k<host>\),)/g;
      patched = replaceUniqueRendererGate(
        patched,
        readyQuery.test(patched) ? [{
          pattern: readyQuery,
          replacement: (...args) => {
            const { head, isDurable, host, get, lspVar, readyAtom, skipToken } = args.at(-1);
            return `${head};/*codey-lsp-durable-host-skip*/if(!${get}(${readyAtom},${host})&&${isDurable}(${host}))return{queryKey:["lsp-configured-languages",${host},"offline"],queryFn:null==${lspVar}?${skipToken}:()=>[],staleTime:1/0};let `;
          },
        }] : [
          { pattern: /(let (?<lspVar>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*\.appServices\?\.lsp,(?<connVar>[$A-Z_a-z][$\w]*)=(?<getFn>[$A-Z_a-z][$\w]*)\([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*,(?<host>[$A-Z_a-z][$\w]*)\)),(?=(?<stateKey>[$A-Z_a-z][$\w]*)="connected"!==\k<getFn>\(\k<connVar>\.state\$\)&&\((?<isDurable>\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\))\(\k<host>\)\|\|\k<getFn>\(\k<connVar>\.error\$\)\?\.code!=="login-required"\)\?\{offline:\k<getFn>\(\k<connVar>\.disconnectCount\$\)\}:\{connected:\k<getFn>\(\k<connVar>\.revision\$\)\};return\{queryKey:\["lsp-configured-languages",\k<host>,\k<stateKey>\],queryFn:null==\k<lspVar>\?(?<skipToken>[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*):\(\)=>\k<lspVar>\.configuredLanguageIds\(\k<host>\),)/g, replacement: replaceOfflineQuery },
          {
            pattern: /("connected"===[$\w]+\([$\w]+\.state\$\)\|\|!(?<isDurable>\(0,[$\w]+\.[$\w]+\))\([$\w]+\)&&[^;]{0,140}\}\),[^;]{0,120}let (?<lspVar>[$\w]+)=[$\w]+\.appServices\?\.lsp,(?<connVar>[$\w]+)=(?<getFn>[$\w]+)\([$\w]+\.[$\w]+,(?<host>[$\w]+)\)),(?=[$\w]+=\k<getFn>\([$\w]+,\k<host>\)\?\{connected:([^}]+)\}:\{offline:\k<getFn>\(\k<connVar>\.disconnectCount\$\)\};return\{queryKey:\["lsp-configured-languages",\k<host>,[$\w]+\],queryFn:null==\k<lspVar>\?(?<skipToken>[$\w]+\.[$\w]+):)/g,
            replacement: replaceOfflineQuery,
          },
        ],
        undefined,
        "durable host lsp configured languages skip",
      );
      function replaceOfflineQuery(...args) {
        const [, prefix] = args;
        const { lspVar, connVar, getFn, host, isDurable, skipToken } = args.at(-1);
        return `${prefix};/*codey-lsp-durable-host-skip*/if("connected"!==${getFn}(${connVar}.state$)&&${isDurable}(${host}))return{queryKey:["lsp-configured-languages",${host},"offline"],queryFn:null==${lspVar}?${skipToken}:()=>[],staleTime:1/0};let `;
      }
    }
    if (
      !source.includes("/*codey-inprogress-null-phase-worked-guard*/")
      && source.includes("workedCompletedAtMs:")
      && source.includes("finalAssistantStartedAtMs:")
      && source.includes("\"worked-for\"")
    ) {
      // 回合进行中不对缺少 phase 标记的自定义模型流式消息提前插入 worked-for 分隔，避免每次工具调用前折叠闪烁（#65908）。
      patched = replaceUniqueRendererGate(
        patched,
        /(if\("in_progress"===[$A-Z_a-z][$\w]*\)\{[\s\S]{0,260}?"final_answer"===(?<msg>[$A-Z_a-z][$\w]*)\.phase)\|\|[$A-Z_a-z][$\w]*===[$A-Z_a-z][$\w]*\.length-1&&null==\k<msg>\.phase&&!(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(\k<msg>\)(?=\)\)return [$A-Z_a-z][$\w]*;return [$A-Z_a-z][$\w]*\.length\})/g,
        (_match, prefix) => `${prefix}/*codey-inprogress-null-phase-worked-guard*/`,
        "in-progress null-phase worked-for guard",
      );
    }
    if (
      !source.includes("/*codey-inprogress-null-phase-collapse-guard*/")
      && source.includes("{isTurnInProgress:")
      && ((source.includes(".phase==null&&") && source.includes(".requestUserInputAsync==null"))
        || (source.includes('.phase&&"async"!==') && source.includes(".requestUserInputAsync)&&"))
        || (source.includes("assistantItem:") && source.includes(".requestUserInputAsync")))
    ) {
      // 回合进行中禁止将缺少 phase 标记的流式消息提前判定为最终回答完成折叠，回合结束后照常折叠（#65908）。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(\(\{isTurnInProgress:(?<isInProgress>[$\w]+),assistantItem:(?<lastMsg>[$\w]+),[^{};]{0,480}\}\),[^;]{0,200}?\{agentActivityItems:[$\w]+,workedForItem:[$\w]+\}=\((?<show>[$\w]+)=[^,;]{0,120}?\([$\w]+\|\|)(?<nullBranch>[$\w]+&&null==\k<lastMsg>\.phase&&"async"!==\k<lastMsg>\.delivery&&null==\k<lastMsg>\.requestUserInputAsync)(?=\),[^,;]{0,120}?\(!\k<isInProgress>\|\|[$\w]+\|\|\k<show>\))/g,
            replacement: (...args) => {
              const [, prefix] = args;
              const { nullBranch, isInProgress } = args.at(-1);
              return `${prefix}/*codey-inprogress-null-phase-collapse-guard*/!${isInProgress}&&${nullBranch}`;
            },
          },
          {
            pattern: /(\{isTurnInProgress:(?<isInProgress>[$A-Z_a-z][$\w]*),assistantItem:(?<lastMsg>[$A-Z_a-z][$\w]*),[\s\S]{0,360}?\),[$A-Z_a-z][$\w]*=\([$A-Z_a-z][$\w]*\|\|)(?<nullBranch>[$A-Z_a-z][$\w]*&&(?:\k<lastMsg>\?\.phase==null&&\k<lastMsg>\?\.delivery!=="async"&&\k<lastMsg>\?\.requestUserInputAsync==null|null==\k<lastMsg>\.phase&&"async"!==\k<lastMsg>\.delivery&&null==\k<lastMsg>\.requestUserInputAsync))(?=\)&&)/g,
            replacement: (...args) => {
              const [, prefix] = args;
              const { nullBranch, isInProgress } = args.at(-1);
              return `${prefix}/*codey-inprogress-null-phase-collapse-guard*/!${isInProgress}&&${nullBranch}`;
            },
          },
        ],
        null,
        "in-progress null-phase collapse guard",
      );
    }
    if (
      !source.includes("/*codey-active-chat-mark-read*/")
      && source.includes("chatGptConversationQueryById$")
      && source.includes("isTranscriptVisible:")
      && source.includes("?.dismissCurrent()")
    ) {
      // 前台当前会话收到回复或异步状态变更为未读时持续清除已读状态与 Dock 角标，避免一次性布尔锁死（#66663）。
      patched = replaceUniqueRendererGate(
        patched,
        [
          {
            pattern: /(?<prefix>Symbol\("pin and history disagree"\)[\s\S]{0,420}?\.current_node\?\?[$A-Z_a-z][$\w]*\((?<stateMod>[$A-Z_a-z][$\w]*)\.(?<nodeProp>[$A-Z_a-z][$\w]*),[$A-Z_a-z][$\w]*\)[\s\S]{0,620}?\.async_status!==(?<unreadConst>[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\.UNREAD)\|\|[$A-Z_a-z][$\w]*\.history_revision!==[$A-Z_a-z][$\w]*\)return [$A-Z_a-z][$\w]*;let [$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\(\k<stateMod>\.(?<asyncProp>[$A-Z_a-z][$\w]*),[$A-Z_a-z][$\w]*\);[\s\S]{0,1600}?if\((?:\([0-9]+,\k<stateMod>\.[$A-Z_a-z][$\w]*\)|\k<stateMod>\.[$A-Z_a-z][$\w]*)\((?<scope>[$A-Z_a-z][$\w]*),(?<convId>[$A-Z_a-z][$\w]*),(?<focused>[$A-Z_a-z][$\w]*)\),!\k<focused>\)return;)let (?<latch>[$A-Z_a-z][$\w]*)=!1;return \k<scope>\.watch\([$A-Z_a-z][$\w]*=>\{let\{get:(?<get>[$A-Z_a-z][$\w]*)\}=[$A-Z_a-z][$\w]*;if\(\k<latch>\)return;let (?<serverId>[$A-Z_a-z][$\w]*)=\k<get>\(\k<stateMod>\.(?<serverIdProp>[$A-Z_a-z][$\w]*),\k<convId>\);null!=\k<serverId>&&"tpp"!==\k<get>\(\k<stateMod>\.(?<originProp>[$A-Z_a-z][$\w]*),\k<convId>\)&&null!=\k<get>\((?<queryMod>[$A-Z_a-z][$\w]*)\.chatGptConversationQueryById\$,\k<serverId>\)\.data&&\(\k<latch>=!0,null==\k<scope>\.get\((?<manualUnread>[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*),\k<convId>\)&&(?<markRead>(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*))\(\k<scope>,\k<serverId>\)\.catch\(\(\)=>\{\k<latch>=!1\}\)\)\}\)/g,
            replacement: (...args) => {
              const { prefix, stateMod, nodeProp, unreadConst, asyncProp, scope, convId, latch, get, serverId, serverIdProp, originProp, queryMod, manualUnread, markRead } = args.at(-1);
              // 组件内可能有同名局部变量。把判断函数与模块里的标记一起声明，使用时才读取枚举。
              const modulePrefix = prefix.replace('Symbol("pin and history disagree")', (symbol) =>
                `${symbol},/*codey-active-chat-mark-read*/__codeyIsUnread=__status=>__status===${unreadConst}`);
              return `${modulePrefix}let ${latch}=!1,__codeyReadKey;return ${scope}.watch(__e=>{let{get:${get}}=__e,__qId=${get}(${stateMod}.${serverIdProp},${convId}),__qData=null==__qId?null:${get}(${queryMod}.chatGptConversationQueryById$,__qId).data,`
                + `__u=__codeyIsUnread(${get}(${stateMod}.${asyncProp},${convId}))||__codeyIsUnread(__qData?.async_status),`
                + `__node=${get}(${stateMod}.${nodeProp},${convId})??__qData?.current_node;if(${latch}||null!=${get}(${manualUnread},${convId}))return;let ${serverId}=__qId;if("tpp"===${get}(${stateMod}.${originProp},${convId})){if(__u){let __tk=\`tpp:\${${serverId}??${convId}}:\${__node??""}:1\`;__tk!==__codeyReadKey&&(__codeyReadKey=__tk,${latch}=!0,${markRead}(${scope},${convId}).then(()=>{__codeyReadKey=void 0}).catch(()=>{}).finally(()=>{${latch}=!1}))}return}if(null!=__qData){let __k=\`\${${serverId}}:\${__node??""}:\${__u?1:0}\`;__k!==__codeyReadKey&&(__codeyReadKey=__k,${latch}=!0,${markRead}(${scope},${serverId}).then(()=>{__u&&(__codeyReadKey=\`\${${serverId}}:\${__node??""}:0\`)}).catch(()=>{}).finally(()=>{${latch}=!1}))}})`;
            },
          },
          {
            pattern: /(?<head>if\(\([0-9]+,(?<stateMod>[$A-Z_a-z][$\w]*)\.q\)\((?<scope>[$A-Z_a-z][$\w]*),(?<convId>[$A-Z_a-z][$\w]*),(?<focused>[$A-Z_a-z][$\w]*)\),!\k<focused>\)return;)let (?<latch>[$A-Z_a-z][$\w]*)=!1;return \k<scope>\.watch\([$A-Z_a-z][$\w]*=>\{let\{get:(?<get>[$A-Z_a-z][$\w]*)\}=[$A-Z_a-z][$\w]*;if\(\k<latch>\)return;let (?<serverId>[$A-Z_a-z][$\w]*)=\k<get>\(\k<stateMod>\.jS,\k<convId>\);null!=\k<serverId>&&"tpp"!==\k<get>\(\k<stateMod>\.uh,\k<convId>\)&&null!=\k<get>\((?<queryMod>[$A-Z_a-z][$\w]*)\.chatGptConversationQueryById\$,\k<serverId>\)\.data&&\(\k<latch>=!0,null==\k<scope>\.get\((?<manualUnread>[$A-Z_a-z][$\w]*\.sx),\k<convId>\)&&(?<markRead>\(0,[$A-Z_a-z][$\w]*\.L4\))\(\k<scope>,\k<serverId>\)\.catch\(\(\)=>\{\k<latch>=!1\}\)\)\}\)/g,
            replacement: (...args) => {
              const { head, stateMod, scope, convId, latch, get, serverId, queryMod, manualUnread, markRead } = args.at(-1);
              return `${head}/*codey-active-chat-mark-read*/let ${latch}=!1,__codeyReadKey;return ${scope}.watch(__e=>{let{get:${get}}=__e,__u=!0===${get}(${stateMod}.oZ,${convId})||"unread"===${get}(${stateMod}.r4,${convId}),__idle=!(0,${stateMod}.QN)(${get}(${stateMod}.F1,${convId})),__node=__idle?${get}(${stateMod}.Od,${convId}):void 0;if(${latch}||null!=${get}(${manualUnread},${convId})||!__idle&&!__u)return;let ${serverId}=${get}(${stateMod}.jS,${convId});if("tpp"===${get}(${stateMod}.uh,${convId})){if(__u){let __tk=\`tpp:\${${serverId}??${convId}}:\${__node??""}:1\`;__tk!==__codeyReadKey&&(__codeyReadKey=__tk,${latch}=!0,${markRead}(${scope},${convId}).then(()=>{__codeyReadKey=void 0}).catch(()=>{}).finally(()=>{${latch}=!1}))}return}if(null!=${serverId}&&null!=${get}(${queryMod}.chatGptConversationQueryById$,${serverId}).data){let __k=\`\${${serverId}}:\${__node??""}:\${__u?1:0}\`;__k!==__codeyReadKey&&(__codeyReadKey=__k,${latch}=!0,${markRead}(${scope},${serverId}).then(()=>{__u&&(__codeyReadKey=\`\${${serverId}}:\${__node??""}:0\`)}).catch(()=>{}).finally(()=>{${latch}=!1}))}})`;
            },
          },
        ],
        null,
        "active conversation mark-read guard",
      );
    }
    if (
      !source.includes("/*codey-browser-sidebar-disposer-export*/")
      && source.includes("removeConversationBrowserStateIfEmpty(")
      && source.includes("ownerRoutePathsByConversation.delete(")
      && source.includes("browser-sidebar-destroy-webview")
    ) {
      // 导出浏览器侧栏的清理入口。
      patched = replaceUniqueRendererGate(
        patched,
        /([$\w.]+\.subscribe\("browser-sidebar-destroy-webview",)/g,
        (_match, subscribeCall) =>
          `/*codey-browser-sidebar-disposer-export*/globalThis.__codeyDisposeBrowserSidebarConversation=__id=>{try{this.removeConversationTabs(__id),this.emitMediaChange()}catch{}},${subscribeCall}`,
        "browser sidebar conversation disposer export",
      );
    }
    if (
      !source.includes("/*codey-browser-sidebar-dispose*/")
      && source.includes("removeConversationBrowserStateIfEmpty(")
      && source.includes("ownerRoutePathsByConversation.delete(")
      && source.includes("evictConversation(")
    ) {
      // 会话删除、归档或丢弃时关闭侧栏标签页并刷新媒体状态。
      patched = replaceUniqueRendererGate(
        patched,
        /(evictConversation\(([$A-Z_a-z][$\w]*),([$A-Z_a-z][$\w]*)\)\{)(?=switch\(\3\.reason\)\{case"archive":case"archive-notification":)/g,
        (_match, prefix, convId, opts) =>
          `${prefix}/*codey-browser-sidebar-dispose*/("delete"===${opts}.reason||"archive"===${opts}.reason||"archive-notification"===${opts}.reason||"discard"===${opts}.reason)&&globalThis.__codeyDisposeBrowserSidebarConversation?.(${convId});`,
        "evict conversation browser sidebar cleanup",
        true,
      );
    }
    if (
      !source.includes("/*codey-reading-paragraph*/")
      && source.includes("routeBookmark:{scrollTop:")
      && source.includes("?.hasSaved()")
      && source.includes("data-content-search-unit-key")
      && source.includes("threadScroll.restore")
    ) {
      // 文件或浏览器标签页改变宽度后，消息顶部不再代表正在阅读的段落（#69033、#68054）。
      // 只扩展离开页面时保存的书签，复用原有测量值，不保留节点和正文。两端必须同时匹配。
      const saved = replaceUniqueRendererGate(
        patched,
        /(\?\.hasSaved\(\)\|\|0===[$\w]+\.clientHeight\?null:\{passage:[$\w]+\?null:)([$\w]+\([$\w]+,[$\w]+\))(?=\}\})/g,
        (_match, head, call) => `${head}/*codey-reading-paragraph*/(passage=>{
          const element=passage.element,message=passage.routeBookmark.message;
          if(message&&element?.localName==="p"){
            const unit=element.closest("[data-content-search-unit-key]");
            const index=Array.prototype.indexOf.call(unit.getElementsByTagName("p"),element);
            if(index>=0)message.codeyParagraph={index,length:element.textContent.length,offset:passage.viewportOffsetPx};
          }
          return passage;
        })(${call})`,
        "save reading paragraph",
      );
      if (saved !== patched) {
        const restored = replaceUniqueRendererGate(
          saved,
          /(let\{message:(?<message>[$\w]+),scrollTop:[$\w]+\}=(?<passage>[$\w]+)\.routeBookmark,(?<unit>[$\w]+)=\k<message>&&[$\w]+\.querySelector\([^;]{1,140}\);if\(null==\k<unit>\|\|null==\k<message>\)return [^;]{1,100};\k<passage>\.element=\k<unit>,\k<passage>\.viewportOffsetPx=\k<message>\.viewportOffsetPx)(?=\})/g,
          (original, _head, message, passage, unit) => `${original};{
            const saved=${message}.codeyParagraph;
            if(saved){
              const paragraph=${unit}.getElementsByTagName("p")[saved.index];
              if(paragraph?.textContent.length===saved.length){
                ${passage}.element=paragraph;
                ${passage}.viewportOffsetPx=saved.offset;
              }
            }
          }`,
          "restore reading paragraph",
        );
        if (restored !== saved) patched = restored;
      }
    }
    if (
      !source.includes("/*codey-virtual-turn-ro-raf*/")
      && source.includes("\"transcript.flushMeasuredHeights\"")
      && source.includes("case\"latest-turn-follow-content\":")
      && source.includes("new ResizeObserver(")
    ) {
      // 虚拟消息列表的 ResizeObserver 回调同步改写祖先高度并触发 flushSync，按 target 合并到下一帧 rAF，
      // 消除流式输出与窗口缩窄时的大量 ResizeObserver loop 全局报错及布局抖动（#67514 / #67738 / #57062）。
      patched = replaceUniqueRendererGate(
        patched,
        /(if\(null!=(?<ref>[$A-Z_a-z][$\w]*)\.current\)return \k<ref>\.current;let (?<ro>[$A-Z_a-z][$\w]*)=)new ResizeObserver\((?<cb>[$A-Z_a-z][$\w]*)\)(;return \k<ref>\.current=\k<ro>,\k<ro>)/g,
        (...args) => {
          const [, prefix, , , , suffix] = args;
          const { cb } = args.at(-1);
          return `${prefix}/*codey-virtual-turn-ro-raf*/(()=>{let __q=new Map,__f=0,__w,__r=new ResizeObserver(__es=>{for(let __e of __es)__q.set(__e.target,__e);0===__f&&(__f=requestAnimationFrame(()=>{__f=0;if(0===__q.size)return;let __b=[...__q.values()];__q.clear(),${cb}(__b,__w)}))});return __w={observe:(__t,__o)=>__r.observe(__t,__o),unobserve:__t=>{__q.delete(__t),__r.unobserve(__t)},disconnect:()=>{0!==__f&&(cancelAnimationFrame(__f),__f=0),__q.clear(),__r.disconnect()},takeRecords:()=>__r.takeRecords()}})()${suffix}`;
        },
        "virtualized turn resize observer raf",
      );
    }
    if (
      source.includes("\"subscribe-live-query\"")
      && source.includes("\"git-live-query-failed\"")
      && source.includes("\"git-live-query-updated\"")
    ) {
      // 外部删除已挂载 Git worktree/目录时，subscribe-live-query 与 git-live-query-failed 会以 1s 与高频 fetch
      // 死循环刷出上万条 spawn_failed 报错；引入连续失败指数退避并在连续失败时失效对应 root 的 git metadata（#67317）。
      if (!patched.includes("/*codey-git-live-query-updated*/")) {
        patched = replaceUniqueRendererGate(
          patched,
          /(subscribe\("git-live-query-updated",(?<ev>[$A-Z_a-z][$\w]*)=>\{let (?<subEntry>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*\.get\(\k<ev>\.subscriptionId\);if\(null!=\k<subEntry>&&\k<subEntry>\.metadata\.query\.method===\k<ev>\.method&&!\(\k<ev>\.generation<\k<subEntry>\.generation\)\)\{)/g,
          (...args) => {
            const [, prefix] = args;
            const { subEntry } = args.at(-1);
            return `${prefix}/*codey-git-live-query-updated*/${subEntry}.__codeyGitFailures=0;`;
          },
          "git live query updated reset failures",
        );
      }
      if (!patched.includes("/*codey-git-live-query-storm-guard*/")) {
        patched = replaceUniqueRendererGate(
          patched,
          /(?<head>function [$A-Z_a-z][$\w]*\((?<err>[$A-Z_a-z][$\w]*)\)\{if\((?<abort>[$A-Z_a-z][$\w]*)\.signal\.aborted\|\|(?<entry>[$A-Z_a-z][$\w]*)\.abortController!==\k<abort>\|\|[$A-Z_a-z][$\w]*\.get\([$A-Z_a-z][$\w]*\)!==\k<entry>\|\|null!=\k<entry>\.retryTimer\)return;let (?<isDisc>[$A-Z_a-z][$\w]*)=(?:\(0,[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*\)|[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\(\k<err>\);)(?<bodyHead>\k<entry>\.retryTimer=setTimeout\(\(\)=>\{[\s\S]{0,360}?\},)\k<isDisc>\?(?<discMs>[$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*):1e3\),\k<isDisc>&&"review-summary"!==\k<entry>\.metadata\.query\.method\?(?<idleFn>[$A-Z_a-z][$\w]*)\(\k<entry>\):(?<inv>(?<qc>[$A-Z_a-z][$\w]*)\.invalidateQueries\(\{exact:!0,queryKey:\k<entry>\.query\.queryKey\}\))(?<tail>\}\k<entry>\.abortController=\k<abort>,)/g,
          (...args) => {
            const { head, entry, isDisc, bodyHead, discMs, idleFn, inv, qc, tail } = args.at(-1);
            return `${head}/*codey-git-live-query-storm-guard*/let __cf=${isDisc}?0:(${entry}.__codeyGitFailures=(${entry}.__codeyGitFailures??0)+1);${bodyHead}${isDisc}?${discMs}:Math.min(6e4,1e3*2**Math.min(6,__cf-1))),${isDisc}?("review-summary"!==${entry}.metadata.query.method?${idleFn}(${entry}):${inv}):(__cf>=2?(2===__cf&&${qc}.invalidateQueries({queryKey:["git","metadata",${entry}.metadata.hostConfig.id],predicate:__q=>__q.state.data?.root===${entry}.metadata.root}),"review-summary"!==${entry}.metadata.query.method&&${idleFn}(${entry})):${inv})${tail}${entry}.__codeyQc=${qc},`;
          },
          "git live query retry backoff",
        );
      }
      if (!patched.includes("/*codey-git-live-query-failed*/")) {
        patched = replaceUniqueRendererGate(
          patched,
          /(subscribe\("git-live-query-failed",(?<fev>[$A-Z_a-z][$\w]*)=>\{let (?<fEntry>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*\.get\(\k<fev>\.subscriptionId\);if\(null==\k<fEntry>\|\|\k<fev>\.generation<\k<fEntry>\.generation\)return;\k<fEntry>\.generation=\k<fev>\.generation,"complete"!==\k<fEntry>\.phase&&\(\k<fEntry>\.phase="failed"\);let\{query:(?<fQuery>[$A-Z_a-z][$\w]*)\}=\k<fEntry>;)(?=if\(\k<fQuery>\.invalidate\(\),!\k<fQuery>\.isActive\(\)\|\|\k<fQuery>\.isStatic\(\)\)return;let [$A-Z_a-z][$\w]*=\k<fQuery>\.fetch\()/g,
          (...args) => {
            const [, prefix] = args;
            const { fEntry, fQuery } = args.at(-1);
            return `${prefix}/*codey-git-live-query-failed*/let __cf=${fEntry}.__codeyGitFailures=(${fEntry}.__codeyGitFailures??0)+1;if(__cf>1){2===__cf&&${fEntry}.__codeyQc?.invalidateQueries({queryKey:["git","metadata",${fEntry}.metadata.hostConfig.id],predicate:__q=>__q.state.data?.root===${fEntry}.metadata.root});${fQuery}.invalidate();return}`;
          },
          "git live query failed storm guard",
        );
      }
    }
    // 旧版通过事件分发器暂停；新版在统一写入点处理，不覆盖宿主回传状态。
    const legacySnooze = source.includes("owlBrowserCrashCounter")
      && /case"request-user-input-auto-resolution-changed":[\s\S]{0,320}?;break\}\(0,[$\w]+\.[$\w]+\)\(/.test(source);
    if (
      !legacySnooze && !source.includes("/*codey-user-input-auto-resolve-disable*/")
      && source.includes("request-user-input-auto-resolution-changed")
      && source.includes("request-user-input-auto-resolution-snapshot")
      && source.includes(".requestId,resolutionState:")
    ) {
      // 快照和增量都经同一状态写入点。按会话中的请求 ID 去重，由宿主回传实际倒计时状态。
      // 普通问题可以暂停，带明确时限的 MCP 请求只会重新计时，不能把后者显示成已暂停。
      patched = replaceUniqueRendererGate(
        patched,
        /(let (?<key>[$\w]+)=\{conversationId:(?<change>[$\w]+)\.conversationId,hostId:[$\w]+\};switch\(\k<change>\.kind\)\{case"removed":\{let [$\w]+=(?<store>[$\w]+)\.get\((?<atom>[$\w]+),\k<key>\);[^{}]{1,160}\}case"updated":)(?<write>\k<store>\.set\(\k<atom>,\k<key>,\{requestId:\k<change>\.requestId,resolutionState:\k<change>\.resolutionState\}\))/g,
        (...args) => {
          const [, head] = args;
          const { key, change, store, atom, write } = args.at(-1);
          return `${head}{/*codey-user-input-auto-resolve-disable*/let __first=${store}.get(${atom},${key})?.requestId!==${change}.requestId;${write};if(__first&&"snoozed"!==${change}.resolutionState.status)globalThis.__codeyAppServices?.requestUserInputAutoResolution?.snooze({...${key},requestId:${change}.requestId})?.[Symbol.dispose]()}`;
        },
        "user input auto resolution snooze",
      );
    }
    if (
      legacySnooze &&
      !source.includes("/*codey-input-snooze-app-services*/")
      && source.includes("request-user-input-auto-resolution-changed")
      && source.includes("request-user-input-auto-resolution-snapshot")
      && source.includes("owlBrowserCrashCounter")
    ) {
      // 保存宿主服务引用，供提问卡片暂停倒计时。
      patched = replaceUniqueRendererGate(
        patched,
        /(([$A-Z_a-z][$\w]*)\.appServices\.owlBrowserCrashCounter)(?=\.subscribe\()/g,
        (_match, expr, servicesHolder) => `(/*codey-input-snooze-app-services*/globalThis.__codeyAppServices=${servicesHolder}.appServices,${expr})`,
        "desktop appServices reference for input snooze",
      );
    }
    if (
      legacySnooze &&
      !source.includes("/*codey-user-input-auto-resolve-disable*/")
      && source.includes("request-user-input-auto-resolution-changed")
      && source.includes("request-user-input-auto-resolution-snapshot")
      && source.includes("owlBrowserCrashCounter")
    ) {
      // 对状态变化和初始快照都暂停倒计时，同一请求只登记一次。
      patched = replaceUniqueRendererGate(
        patched,
        /(case"request-user-input-auto-resolution-changed":)(if\("timed-out"===([$A-Z_a-z][$\w]*)\.change\.kind\)\{[\s\S]{0,240}?;break\}\(0,([$A-Z_a-z][$\w]*\.[$A-Z_a-z][$\w]*)\)\(([$A-Z_a-z][$\w]*),\3\.hostId,\3\.change\),"removed"===\3\.change\.kind&&\([^;]+\);break;case"request-user-input-auto-resolution-snapshot":for\(let\{conversationId:([$A-Z_a-z][$\w]*),requestId:([$A-Z_a-z][$\w]*),resolutionState:([$A-Z_a-z][$\w]*)\}of \3\.pendingRequests\)\(0,\4\)\(\5,\3\.hostId,\{kind:"updated",conversationId:\6,requestId:\7,resolutionState:\8\}\);break)/g,
        (_match, caseHead, body, msg, _applyState, _store, snapConv, snapReq, snapState) =>
          `${caseHead}/*codey-user-input-auto-resolve-disable*/(()=>{let __s=globalThis.__codeySnoozedInputRequests??(globalThis.__codeySnoozedInputRequests=new Set),__k=\`\${${msg}.hostId}:\${${msg}.change.requestId}\`;if("removed"===${msg}.change.kind)__s.delete(__k);else if("updated"===${msg}.change.kind&&"snoozed"!==${msg}.change.resolutionState?.status&&!__s.has(__k)){__s.size>=256&&__s.clear(),__s.add(__k);try{globalThis.__codeyAppServices?.requestUserInputAutoResolution?.snooze?.({conversationId:${msg}.change.conversationId,hostId:${msg}.hostId,requestId:${msg}.change.requestId})}catch{}}})();${body.replace(`for(let{conversationId:${snapConv},requestId:${snapReq},resolutionState:${snapState}}of ${msg}.pendingRequests)`, `for(let{conversationId:${snapConv},requestId:${snapReq},resolutionState:${snapState}}of ${msg}.pendingRequests){let __s=globalThis.__codeySnoozedInputRequests??(globalThis.__codeySnoozedInputRequests=new Set),__k=\`\${${msg}.hostId}:\${${snapReq}}\`;if("snoozed"!==${snapState}?.status&&!__s.has(__k)){__s.size>=256&&__s.clear(),__s.add(__k);try{globalThis.__codeyAppServices?.requestUserInputAutoResolution?.snooze?.({conversationId:${snapConv},hostId:${msg}.hostId,requestId:${snapReq}})}catch{}}`).replace(/;break$/, ";}break")}`,
        "user input auto resolution snooze dispatch",
      );
    }
    if (
      legacySnooze &&
      !source.includes("/*codey-input-state-snoozed*/")
      && source.includes("request-user-input-auto-resolution-changed")
      && source.includes("request-user-input-auto-resolution-snapshot")
      && source.includes("owlBrowserCrashCounter")
    ) {
      // 提问卡片按已暂停状态渲染。
      patched = replaceUniqueRendererGate(
        patched,
        /(case"removed":\{let [$A-Z_a-z][$\w]*=[$A-Z_a-z][$\w]*\.get\([$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*\);[$A-Z_a-z][$\w]*\?\.requestId===([$A-Z_a-z][$\w]*)\.requestId&&[$A-Z_a-z][$\w]*\.set\([$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*,null\);break\}case"updated":[$A-Z_a-z][$\w]*\.set\([$A-Z_a-z][$\w]*,[$A-Z_a-z][$\w]*,\{requestId:\2\.requestId,resolutionState:)\2\.resolutionState(\}\))/g,
        (_match, prefix, _change, suffix) => `${prefix}/*codey-input-state-snoozed*/{status:"snoozed"}${suffix}`,
        "user input auto resolution state snoozed",
      );
    }
    if (
      !source.includes("/*codey-computer-use-win-beta*/") &&
      source.includes("isComputerUseGateEnabled:") &&
      source.includes("areRequiredFeaturesEnabled:") &&
      source.includes("windows_computer_use")
    ) {
      // 解锁 Codex 内置 Computer Use（macOS / Windows）：放行客户端 Statsig 灰度门禁
      // 与 Windows 账号侧 beta_settings 检查，保留管理员 allowBrowserAndComputerUse
      // 策略及用户 config.toml 中显式关闭 computer_use 的开关。
      patched = replaceUniqueRendererGate(
        patched,
        /,(?<winBeta>[$A-Z_a-z][$\w]*)="windows"===[$A-Z_a-z][$\w]*&&![$A-Z_a-z][$\w]*,(?<winGate>[$A-Z_a-z][$\w]*)=[$A-Z_a-z][$\w]*&&\k<winBeta>;(?=[\s\S]{0,1600}?beta_settings\?\.windows_computer_use)/g,
        (...args) => {
          const { winBeta, winGate } = args.at(-1);
          return `,${winBeta}=/*codey-computer-use-win-beta*/!1,${winGate}=!1;`;
        },
        "windows computer use beta requirement",
      );
    }
    if (
      !source.includes("/*codey-computer-use-gate*/") &&
      source.includes("isComputerUseGateEnabled:") &&
      source.includes("areRequiredFeaturesEnabled:") &&
      source.includes("windows_computer_use")
    ) {
      // 解锁 Codex 内置 Computer Use（macOS / Windows）：放行客户端 Statsig 灰度门禁
      // 与 Windows 账号侧 beta_settings 检查，保留管理员 allowBrowserAndComputerUse
      // 策略及用户 config.toml 中显式关闭 computer_use 的开关。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<prefix>\{areRequirementsPending:[$A-Z_a-z][$\w]*,areRequiredFeaturesEnabled:[$A-Z_a-z][$\w]*,[^{}]{0,240}?isComputerUseGateEnabled:)[$A-Z_a-z][$\w]*(?<suffix>,isHostCompatiblePlatform:"macOS"===[$A-Z_a-z][$\w]*\|\|"windows"===[$A-Z_a-z][$\w]*,isPlatformLoading:[$A-Z_a-z][$\w]*,windowType:"electron"\})/g,
        (...args) => {
          const { prefix, suffix } = args.at(-1);
          return `${prefix}/*codey-computer-use-gate*/!0${suffix}`;
        },
        "computer use availability gate",
      );
    }
    if (
      !source.includes("/*codey-desktop-features-sync*/") &&
      (source.includes("electron-desktop-features-changed") || source.includes(".setFeatures({")) &&
      source.includes("browserUseTinysky:") &&
      source.includes("nodeReplEnforceModelCheck:") &&
      source.includes("deferCuaTools:")
    ) {
      // 确保离线或 API Key / 本地路由模式下及时向 Electron 主进程同步桌面特性，
      // 启用 unified-computer-use（cua_repl）直出工具并关闭 node_repl 官方模型名限制。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<head>\.isLoading\|\|)(?:![$A-Z_a-z][$\w]*&&"statsig-disabled"===[$A-Z_a-z][$\w]*\.reason\|\|)(?=[\s\S]{0,360}?(?:\.dispatchMessage\("electron-desktop-features-changed",|\.setFeatures\()\{)/g,
        (...args) => `${args.at(-1).head}/*codey-desktop-features-sync*/`,
        "desktop features sync statsig guard",
      );
    }
    if (
      !source.includes("/*codey-cua-features*/") &&
      (source.includes("electron-desktop-features-changed") || source.includes(".setFeatures({")) &&
      source.includes("browserUseTinysky:") &&
      source.includes("nodeReplEnforceModelCheck:") &&
      source.includes("deferCuaTools:")
    ) {
      // 确保离线或 API Key / 本地路由模式下及时向 Electron 主进程同步桌面特性，
      // 启用 unified-computer-use（cua_repl）直出工具并关闭 node_repl 官方模型名限制。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<head>(?:\.dispatchMessage\("electron-desktop-features-changed",|\.setFeatures\()\{[\s\S]{0,700}?\bdeferCuaTools:)[$A-Z_a-z][$\w]*(?<mid1>,[\s\S]{0,700}?\bbrowserUseTinysky:)[$A-Z_a-z][$\w]*(?<mid2>,[\s\S]{0,700}?\bcomputerUse:[$A-Z_a-z][$\w]*\.available,[\s\S]{0,280}?\bnodeReplEnforceModelCheck:)[$A-Z_a-z][$\w]*(?=,)/g,
        (...args) => {
          const { head, mid1, mid2 } = args.at(-1);
          return `${head}/*codey-cua-features*/!1${mid1}!0${mid2}!1`;
        },
        "desktop computer use runtime features",
      );
    }
    if (
      !source.includes("/*codey-hosted-model-list*/") &&
      source.includes("includeUltraReasoningEffort:") &&
      source.includes("teamCatalog:") &&
      source.includes("1186680773") &&
      source.includes("model/list")
    ) {
      // 宿主托管 AppServerManager 时 model/list 经 RPC 存根直达宿主，不再经过
      // AppServerRequestClient.onResult；在查询函数出口同步改写本地目录结果，
      // 避免原生列表覆盖当前模型目录。
      patched = replaceUniqueRendererGate(
        patched,
        /(?<prefix>\(\{(?=[^{}]*\bhostId\s*:\s*(?<host>[$A-Z_a-z][$\w]*))(?=[^{}]*\bteamCatalog\s*:\s*(?<team>[$A-Z_a-z][$\w]*))[^{}]*\bincludeUltraReasoningEffort\s*:[^{}]*\}\s*,\s*\{[^{}]*\}\)\s*=>\s*\{[\s\S]{0,2400}?\bqueryFn\s*:\s*)(?<queryFn>async\s*(?:\(\{[^{}]*\}\)|[$A-Z_a-z][$\w]*)\s*=>\s*\{[\s\S]{0,1200}?\.sendRequest\(\s*(?<quote>["'`])model\/list\k<quote>[\s\S]{0,600}?\})(?=\s*,\s*select\s*:)/g,
        (...args) => {
          const { prefix, host, team, queryFn } = args.at(-1);
          return `${prefix}/*codey-hosted-model-list*/(...__codeyArgs)=>(${queryFn})(...__codeyArgs).then(__codeyRes=>null==${team}?globalThis.__codeyModelWhitelistPatch?.rewriteIncomingResult?.("model/list",__codeyRes,${host})??__codeyRes:__codeyRes)`;
        },
        "hosted model list query rewrite",
      );
    }
    return patched;
  };
  // Codex 样式表中的 :has([data-state=open]) 等规则会让 data-state 进入 Blink
  // RuleFeatureSet 的 :has() 失效集，悬停侧栏行切换提示气泡 data-state 时触发
  // 整页样式重算。改写为普通属性选择器 [data-codey-open-within]，由注入脚本仅在
  // 出现 data-state="open" 时同步到容器。
  const openStateCssPatchedMarker = "--codey-css-open-state-has-patched";
  const openWithinClassesProperty = "--codey-open-within-classes";
  const openStateCssAriaAndDataStateHasPattern =
    /:has\(\s*\[\s*aria-expanded\s*=\s*(?:"true"|'true'|true)\s*\]\s*,\s*\[\s*data-state\s*=\s*(?:"open"|'open'|open)\s*\]\s*\)/g;
  const openStateCssDataStateHasPattern =
    /:has\(\s*(?::is\(\s*(?:>\s*)?(?:button)?\[\s*data-state\s*=\s*(?:"open"|'open'|open)\s*\]\s*\)|(?:>\s*)?(?:button)?\[\s*data-state\s*=\s*(?:"open"|'open'|open)\s*\])\s*\)/g;
  const openStateCssModalHasClosedPattern =
    /\[aria-modal\s*=\s*(?:"true"|'true'|true)\s*\]:not\(\s*\[\s*data-state\s*=\s*(?:"closed"|'closed'|closed)\s*\]\s*\)/g;
  const openWithinDirectSelectorClassPattern =
    /\.((?:\\[0-9a-fA-F]{1,6}\s?|\\.|[A-Za-z0-9_-])+)\s*>\s*\*\s*\)/g;
  const openWithinAncestorSelectorClassPattern =
    /\.((?:\\[0-9a-fA-F]{1,6}\s?|\\.|[A-Za-z0-9_-])+)(?:\)|\s)*?(?=:is\([^)]*\[data-codey-open-within\]|\[data-codey-open-within\])/g;
  const unescapeCssClassToken = (rawToken) =>
    String(rawToken || "")
      .replace(/\\([0-9a-fA-F]{1,6})\s?/g, (_, hex) => {
        const codePoint = Number.parseInt(hex, 16);
        return Number.isFinite(codePoint) ? String.fromCodePoint(codePoint) : "";
      })
      .replace(/\\(.)/g, "$1");
  const splitTopLevelCssSelectors = (selectorHeader) => {
    const parts = [];
    let start = 0;
    let parenDepth = 0;
    let bracketDepth = 0;
    let quote = "";
    for (let i = 0; i < selectorHeader.length; i += 1) {
      const ch = selectorHeader[i];
      if (quote) {
        if (ch === "\\") {
          i += 1;
        } else if (ch === quote) {
          quote = "";
        }
        continue;
      }
      if (ch === "\\") {
        i += 1;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
      } else if (ch === "(") {
        parenDepth += 1;
      } else if (ch === ")") {
        if (parenDepth > 0) parenDepth -= 1;
      } else if (ch === "[") {
        bracketDepth += 1;
      } else if (ch === "]") {
        if (bracketDepth > 0) bracketDepth -= 1;
      } else if (ch === "," && parenDepth === 0 && bracketDepth === 0) {
        parts.push(selectorHeader.slice(start, i));
        start = i + 1;
      }
    }
    parts.push(selectorHeader.slice(start));
    return parts;
  };
  // #68133: Codex 26.1212 将大量悬停反馈写成了仅匹配 browser 窗口的规则，在 Electron 下完全失效。
  // 仅对包含 :hover 的规则头补齐 electron，保留非 hover 的 browser 布局间距规则不变。
  const browserOnlyHoverRuleHeaderPattern =
    /([{};]|^)([^{};]*\[data-codex-window-type=browser\][^{};]*)(?=\{)/g;
  // #68113: Menu.Group 编译出的无作用域 :has(div:not([role=group]))~ 会把全页含 div 的祖先
  // 纳入 Blink :has() 失效集，打字或 IME 组合触发同步布局时重算整棵文档树；收敛到菜单容器内。
  const unscopedMenuGroupHasPattern =
    /(^|[{};,])\s*:has\(div:not\(\[role=group\]\)\)~/g;
  const patchCodexRendererCssAsset = (source) => {
    if (source.includes(openStateCssPatchedMarker)) {
      return source;
    }
    const hasOpenState =
      source.includes("data-state") &&
      (source.includes(":has(") || source.includes("[aria-modal"));
    const hasBrowserHover =
      source.includes("[data-codex-window-type=browser]") &&
      source.includes(":hover");
    const hasUnscopedMenuGroupHas = source.includes(":has(div:not([role=group]))~");
    if (!hasOpenState && !hasBrowserHover && !hasUnscopedMenuGroupHas) {
      return source;
    }
    const directClasses = new Set();
    const ancestorClasses = new Set();
    const buttonAncestorClasses = new Set();
    const replaceOpenState = (input, pattern, replacement) => input.replace(
      pattern,
      (_match, offset) => {
        let start = offset;
        while (start > 0) {
          const ch = input.charCodeAt(start - 1);
          if (ch === 125 || ch === 123 || ch === 59) break;
          start -= 1;
        }
        const snippet = `${input.slice(start, offset)}[data-codey-open-within]`;
        for (const match of snippet.matchAll(openWithinDirectSelectorClassPattern)) {
          const token = unescapeCssClassToken(match[1]);
          if (token) {
            directClasses.add(token);
            ancestorClasses.add(token);
          }
        }
        for (const match of snippet.matchAll(openWithinAncestorSelectorClassPattern)) {
          const token = unescapeCssClassToken(match[1]);
          if (!token) continue;
          if (token.includes("button[data-state=open]")) {
            buttonAncestorClasses.add(token);
          } else {
            ancestorClasses.add(token);
          }
        }
        return replacement;
      },
    );
    const dataStatePatched = replaceOpenState(source, openStateCssDataStateHasPattern, "[data-codey-open-within]");
    let patched = replaceOpenState(
      dataStatePatched,
      openStateCssAriaAndDataStateHasPattern,
      ":is(:has([aria-expanded=true]),[data-codey-open-within])",
    );
    if (hasOpenState) {
      patched = patched.replace(openStateCssModalHasClosedPattern, () => {
        return "[data-codey-active-modal]";
      });
    }
    if (hasUnscopedMenuGroupHas) {
      patched = patched.replace(unscopedMenuGroupHasPattern, (_match, sep) => {
        return `${sep}:where([role=menu],[role=listbox]) :has(div:not([role=group]))~`;
      });
    }
    if (hasBrowserHover) {
      patched = patched.replace(
        browserOnlyHoverRuleHeaderPattern,
        (full, boundary, selector) => {
          if (!selector.includes(":hover")) {
            return full;
          }
          let branchReplaced = false;
          const nextSelector = splitTopLevelCssSelectors(selector)
            .map((branch) => {
              if (
                !branch.includes("[data-codex-window-type=browser]") ||
                !branch.includes(":hover") ||
                branch.includes("[data-codex-window-type=electron]")
              ) {
                return branch;
              }
              branchReplaced = true;
              return branch.replace(
                /\[data-codex-window-type=browser\]/g,
                ":is([data-codex-window-type=browser],[data-codex-window-type=electron])",
              );
            })
            .join(",");
          if (!branchReplaced) {
            return full;
          }
          return `${boundary}${nextSelector}`;
        },
      );
    }
    if (patched === source) return source;
    const meta = encodeURIComponent(JSON.stringify({
      d: [...directClasses],
      a: [...ancestorClasses],
      b: [...buttonAncestorClasses],
    }));
    return `${patched}\n:root{${openStateCssPatchedMarker}:1;${openWithinClassesProperty}:"${meta}"}\n`;
  };
  const isCodexRendererCssAssetUrl = (requestUrl) => {
    try {
      const url = new URL(requestUrl);
      if (url.protocol !== "app:") return false;
      const match = /^\/assets\/(?:async\/)?([a-z0-9_~.-]+)\.css$/i.exec(
        url.pathname,
      );
      if (!match) return false;
      const stem = match[1];
      if (!stem || stem.startsWith(".")) return false;
      return stem
        .split(/[-~.]/)
        .some((segment) => /^[a-f0-9]{8,32}$/i.test(segment));
    } catch {
      return false;
    }
  };
  const isCodexRendererAssetUrl = (requestUrl) => {
    try {
      const url = new URL(requestUrl);
      return (
        url.protocol === "app:" &&
        url.pathname.includes("/assets/") &&
        (
          /\/(?:(?:app-initial|app-primary|app-shared|codex-composer-adapter|initialize-app-host-services|renderer-app-server-managers|webview-page|general-settings|model-list-filter|windows-model-controls|use-service-tier-settings|read-service-tier-for-request|subagent-activity-chip-group)(?:[~-][^/]*)?)\.(?:c|m)?js$/i.test(
            url.pathname,
          ) ||
          /^\/assets\/(?:async\/)?\d{1,10}\.[a-f0-9]{8,32}\.js$/i.test(url.pathname) ||
          isCodexRendererCssAssetUrl(requestUrl) ||
          (
            disablePet &&
            /\/(?:(?:appearance-settings|pet-settings|pets-settings|app-runtime)(?:[~-][^/]*)?)\.(?:c|m)?js$/i.test(
              url.pathname,
            )
          )
        )
      );
    } catch {
      return false;
    }
  };
  // CDP Fetch 拦截入口：输入响应体文本，返回改写后的文本；null 表示放行原响应。
  globalThis.__codeyRendererPatchEntry = (requestUrl, source, outcome) => {
    try {
      if (typeof requestUrl !== "string" || typeof source !== "string") {
        return null;
      }
      if (!isCodexRendererAssetUrl(requestUrl)) return null;
      let patched;
      const previousRendererPatchFailures = activeRendererPatchFailures;
      // 正常资源无需逐字符计算指纹。只在首次失配和同一地址重试时判别源码。
      const cached = rendererPatchFailuresByUrl.get(requestUrl);
      const fingerprint = cached && rendererPatchSourceFingerprint(source);
      const failures = cached && cached.fingerprint === fingerprint ? cached.failures : new Set();
      if (cached) rendererPatchFailuresByUrl.delete(requestUrl);
      if (outcome) outcome.cachedFailures = failures.size;
      activeRendererPatchFailures = failures;
      try {
        patched = isCodexRendererCssAssetUrl(requestUrl)
          ? patchCodexRendererCssAsset(source)
          : patchCodexRendererAsset(source);
      } catch (error) {
        // 渲染器压缩代码会随版本变化。可选界面补丁失败时放行原响应，
        // 避免模块请求失败导致启动页停留。
        recordCodeyPatchFailure("patch_codex_renderer_asset", error, {
          requestUrl,
        });
        try {
          console.error("Codey skipped an incompatible Codex renderer patch", error);
        } catch {}
        return null;
      } finally {
        activeRendererPatchFailures = previousRendererPatchFailures;
        if (failures.size > 0) {
          rendererPatchFailuresByUrl.set(requestUrl, {
            fingerprint: fingerprint ?? rendererPatchSourceFingerprint(source),
            failures,
          });
          if (rendererPatchFailuresByUrl.size > maxRendererPatchFailureKeys) {
            rendererPatchFailuresByUrl.delete(rendererPatchFailuresByUrl.keys().next().value);
          }
        }
      }
      return patched === source ? null : patched;
    } catch (error) {
      try {
        console.error("[Codey] renderer asset patch entry failed", error);
      } catch {}
      return null;
    }
  };
  globalThis.__codeyRendererPatchInstalled = true;
})();
