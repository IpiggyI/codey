// Development-only preview data and a mock Codey bridge API. Loaded from
// main.tsx via a dynamic import that only exists in Vite dev builds, so this
// module never ships in the production overlay.
import type {
  ChannelEntry,
  ChannelList,
  ProviderStatus,
  Config,
  ConfigApplyStatus,
  ModelState,
  OfficialAccount,
  OfficialUsageSnapshot,
} from "../App.types";
import {
  AUTO_REVIEW_MODEL,
  includesModelId,
  modelIdsEqual,
  modelKey,
  uniqueModelIds,
} from "../modelIds";
import { validateNtfyTopic } from "../notifications/types";
import { createCodexExtensionsPreview } from "./codexExtensionsMock";
import { previewOfficialModels, previewUpstreamModels } from "./previewModels";

const OFFICIAL_ACCOUNT_COMMANDS = new Set<string>([
  "list_official_accounts",
  "import_current_codex_login",
  "import_official_account_credential",
  "export_official_account_credential",
  "start_official_account_login",
  "poll_official_account_login",
  "submit_official_account_login_callback",
  "cancel_official_account_login",
  "set_default_official_account",
  "remove_official_account",
  "query_official_account_usage",
  "query_official_account_subscription",
  "store_official_account_usage",
]);

let previewStorageCleanedIds = new Set<string>();
let previewStorageCancelledScanIds = new Set<string>();
const previewStorageScanStarts = new Map<string, number>();
const PREVIEW_STORAGE_SCAN_MS = 1_600;
const PREVIEW_STORAGE_STAGES = [
  "旧版本遗留数据", "Codex 临时文件", "页面补丁缓存", "会话传输暂存", "启动配置备份",
  "诊断日志历史副本", "Codex 缓存", "Codex 应用缓存",
  "会话与索引核对", "已删除会话残留", "数据库空闲空间", "空间占用统计",
];
const PREVIEW_APP = `${"/Users/demo"}/Library/Application Support/Codex`;
const PREVIEW_HOME = "/Users/demo";
const PREVIEW_CONFIG = `${PREVIEW_HOME}/Library/Application Support/com.Codey.Codey`;
const PREVIEW_STATE = `${PREVIEW_HOME}/.codex-session-delete`;
const PREVIEW_CODEX = `${PREVIEW_HOME}/.codex`;
const previewStorageChildren = {
  "legacy-residues:session-backups": {
    title: "旧版会话删除备份", path: `${PREVIEW_CONFIG}/session-backups`, count: 1, countUnit: "个目录", sizeBytes: 545_259_520,
  },
  "legacy-residues:provider-sync-db": {
    title: "旧版供应商同步数据库备份", path: `${PREVIEW_CODEX}/backups_state/provider-sync`, count: 5, countUnit: "份备份", sizeBytes: 100_663_296,
  },
  "legacy-residues:codey-main": {
    title: "旧版 Codey 启动注入文件", path: `${PREVIEW_CODEX}/codey-main`, count: 1, countUnit: "个目录", sizeBytes: 2_097_152,
  },
  "rotated-logs:diagnostic": {
    title: "Codey 诊断日志轮转副本", path: PREVIEW_STATE, count: 2, countUnit: "个文件", sizeBytes: 20_971_520,
  },
  "rotated-logs:subagent-trace": {
    title: "子代理追踪归档", path: `${PREVIEW_CODEX}/codey-subagent-gate-v3`, count: 1, countUnit: "个文件", sizeBytes: 8_388_608,
  },
  "codex-caches:remote-catalogs": {
    title: "Codex 应用与插件目录缓存", path: `${PREVIEW_CODEX}/cache`, count: 4, countUnit: "项", sizeBytes: 8_598_323,
  },
  "deleted-sessions:history:thread_history_1.sqlite": {
    title: "线程历史中的已删除会话", path: `${PREVIEW_CODEX}/thread_history_1.sqlite`, count: 471, countUnit: "个会话", sizeBytes: 310_995_889,
  },
  "deleted-sessions:session-models": {
    title: "Codey 会话模型记录", path: `${PREVIEW_CODEX}/codey-session-models`, count: 1582, countUnit: "个文件", sizeBytes: 164_323,
  },
  "deleted-sessions:plans": {
    title: "Codex 计划文件", path: `${PREVIEW_CODEX}/plans`, count: 2, countUnit: "个目录", sizeBytes: 33_418,
  },
  "database-space:thread_history_1.sqlite": {
    title: "thread_history_1.sqlite", path: `${PREVIEW_CODEX}/thread_history_1.sqlite`, count: 1, countUnit: "个数据库", sizeBytes: 594_923_520,
  },
  "database-space:state_5.sqlite": {
    title: "state_5.sqlite", path: `${PREVIEW_CODEX}/state_5.sqlite`, count: 1, countUnit: "个数据库", sizeBytes: 12_394_496,
  },
  "codex-temp:arg0": {
    title: "已退出进程的命令别名目录", path: `${PREVIEW_CODEX}/tmp/arg0`, count: 80, countUnit: "个目录", sizeBytes: 0,
  },
  "codex-temp:temp-git": {
    title: "临时 Git 克隆目录", path: `${PREVIEW_CODEX}/.tmp`, count: 43, countUnit: "个目录", sizeBytes: 0,
  },
  "codex-app-cache:render-cache": {
    title: "渲染与组件缓存", path: PREVIEW_APP, count: 11, countUnit: "个目录", sizeBytes: 58_457_406,
  },
  "codex-app-cache:old-logs": {
    title: "7 天前的应用日志", path: `/Users/demo/Library/Logs/com.openai.codex`, count: 6, countUnit: "项", sizeBytes: 9_437_184,
  },
} as const;
type PreviewStorageChildId = keyof typeof previewStorageChildren;

function previewStorageGroup(
  id: string,
  group: "recommended" | "manual",
  category: string,
  title: string,
  sourceLabel: string,
  basis: string,
  impact: string,
) {
  const children = (Object.keys(previewStorageChildren) as PreviewStorageChildId[])
    .filter((childId) => childId.startsWith(`${id}:`) && !previewStorageCleanedIds.has(childId))
    .map((childId) => ({ id: childId, ...previewStorageChildren[childId] }));
  if (children.length === 0) return false as const;
  return {
    id, group, category, title, sourceLabel, basis, impact,
    count: children.length,
    countUnit: "项",
    sizeBytes: children.reduce((sum, child) => sum + child.sizeBytes, 0),
    showSize: true,
    selectable: true,
    defaultSelected: group === "recommended",
    paths: children.map((child) => ({ path: child.path, sizeBytes: child.sizeBytes, note: child.title })),
    pathsTruncatedCount: 0,
    children,
  };
}

function previewStorageOverview(cleanable: Array<{ path: string; sizeBytes: number }>) {
  const roots = [
    {
      id: "codex-home", label: "Codex 数据目录", path: PREVIEW_CODEX,
      entries: [
        ["thread_history_1.sqlite", "Codex 线程历史数据库", 1_408_249_152, 3, false],
        ["backups_state", "Codex 与 Codey 维护备份", 101_711_872, 42, true],
        ["sessions", "会话正文", 96_468_992, 412, true],
        ["computer-use", "Computer Use 组件", 68_157_440, 1_204, true],
        ["plugins", "已安装的 Codex 插件", 66_060_288, 2_310, true],
        [".tmp", "Codex 临时文件", 39_845_888, 980, true],
        ["state_5.sqlite", "Codex 状态数据库", 20_447_232, 3, false],
        ["codey-subagent-gate-v3", "Codey 子代理状态", 14_680_064, 70, true],
        ["cache", "Codex 远端目录缓存", 8_598_323, 4, true],
        ["codey-main", undefined, 2_097_152, 9, true],
      ] as const,
      otherEntriesCount: 61, otherEntriesBytes: 14_155_776,
    },
    {
      id: "codey-config", label: "Codey 配置目录", path: PREVIEW_CONFIG,
      entries: [
        ["session-backups", "旧版会话删除备份", 545_259_520, 227, true],
        ["notification-outbox.sqlite3", "通知发送队列", 532_480, 2, false],
        ["config.json", "Codey 配置", 55_861, 1, false],
      ] as const,
      otherEntriesCount: 18, otherEntriesBytes: 1_310_720,
    },
    {
      id: "codey-state", label: "Codey 状态目录", path: PREVIEW_STATE,
      entries: [
        ["codey.log.1", "Codey 诊断日志", 10_485_760, 1, false],
        ["codey.log.2", "Codey 诊断日志", 10_485_760, 1, false],
        ["renderer-patch-cache", "页面补丁缓存", 20_971_520, 38, true],
        ["codey.log", "Codey 诊断日志", 6_291_456, 1, false],
      ] as const,
      otherEntriesCount: 14, otherEntriesBytes: 262_144,
    },
    {
      id: "codex-app", label: "Codex 应用数据目录", path: PREVIEW_APP,
      entries: [
        ["artifact-sessions", "产物运行环境", 232_783_872, 1_420, true],
        ["component_crx_cache", "组件下载缓存", 35_651_584, 12, true],
        ["Default", "浏览器配置与缓存", 30_408_704, 640, true],
        ["WasmTtsEngine", "浏览器组件", 24_117_248, 9, true],
        ["GraphiteDawnCache", "渲染缓存", 13_631_488, 40, true],
      ] as const,
      otherEntriesCount: 48, otherEntriesBytes: 29_360_128,
    },
  ];
  return roots.map((root) => {
    const entries = root.entries
      .map(([name, description, sizeBytes, fileCount, isDir]) => {
        const path = `${root.path}/${name}`;
        const cleanableBytes = Math.min(
          sizeBytes,
          cleanable.filter((item) => item.path === path || item.path.startsWith(`${path}/`)).reduce((sum, item) => sum + item.sizeBytes, 0),
        );
        return { name, path, description, sizeBytes, fileCount, isDir, cleanableBytes };
      })
      .sort((a, b) => b.sizeBytes - a.sizeBytes);
    const totalBytes = entries.reduce((sum, entry) => sum + entry.sizeBytes, 0) + root.otherEntriesBytes;
    return {
      id: root.id, label: root.label, path: root.path, totalBytes,
      cleanableBytes: Math.min(totalBytes, cleanable.filter((item) => item.path.startsWith(root.path)).reduce((sum, item) => sum + item.sizeBytes, 0)),
      entries, otherEntriesCount: root.otherEntriesCount, otherEntriesBytes: root.otherEntriesBytes, incomplete: false,
    };
  });
}

// 在 Vite 开发模式下，若未通过 Codey Bridge/Token 访问，自动注入 Mock 接口方便 UI 调试
if (import.meta.env.DEV) {
  if (!window.__codeyInvokeApi) {
    console.log("[Dev Mode] Auto-injecting Codey Mock API");
    const previewClientPlatform =
      new URLSearchParams(window.location.search).get("platform") === "windows"
        ? "windows"
        : "macos";
    const previewLaunchId = `preview-${Date.now()}`;
    const configRepairPreview = new URLSearchParams(window.location.search).get("configRepair");
    const channelFallbackPreview = new URLSearchParams(window.location.search).get("channelFallback") === "1";
    // ?officialSwitchDisabled=1 预览 Codex 凭据存储不是 file 模式时禁用导入当前登录与切换。
    const officialSwitchDisabledPreview = new URLSearchParams(window.location.search).get("officialSwitchDisabled") === "1";
    // ?codexConfigModel=gpt-5.5 预览 Codex 配置里有顶层 model 时的切换模型来源；默认没有。
    const previewCodexConfigModel = new URLSearchParams(window.location.search).get("codexConfigModel")?.trim() || null;
    // ?officialBrowser=0 预览未能自动打开浏览器时显示授权地址。
    const officialBrowserPreview = new URLSearchParams(window.location.search).get("officialBrowser") !== "0";
    // ?officialCallback=0 预览登录回调端口被占用：开始登录后只能粘贴回调地址完成。
    const officialCallbackPreview = new URLSearchParams(window.location.search).get("officialCallback") !== "0";
    // ?officialInvalid=1 预览账号库里有凭据失效的账号。
    const officialInvalidPreview = new URLSearchParams(window.location.search).get("officialInvalid") === "1";
    const previewEndpoints = {
      primary: "https://primary.example.invalid/v1",
      backup: "https://backup.example.invalid/v1",
      feishu: "https://webhook.example.invalid/feishu/preview-only",
      wecom: "https://webhook.example.invalid/wecom/preview-only?key=preview",
      ntfy: "https://ntfy.example.invalid",
    } as const;
    type PreviewProfile = {
      id: string;
      name: string;
      shortName: string;
      baseUrl: string;
      apiKey: string;
      upstreamProtocol: "openaiResponses" | "openaiChatCompletions";
      authMode: "apiKey" | "officialAccount";
      apiKeyConfigured: boolean;
      clearApiKey: boolean;
      sourceProviderId?: string;
      officialAccount: boolean;
      supportsRemoteCompaction: boolean;
      supportsNativeWebSearch: boolean;
      supportsAutoReview: boolean;
    };
    let previewActiveProfileId = "primary";
    // 预览中保存后先返回应用中，下一次运行状态查询时完成应用。
    let previewConfigApply: ConfigApplyStatus | null = null;
    let previewRoutes: PreviewProfile[] = [
        {
          id: "primary",
          name: "主力代理 (ChatGPT)",
          shortName: "主",
          baseUrl: previewEndpoints.primary,
          apiKey: "preview-route-primary-key",
          upstreamProtocol: "openaiResponses",
          authMode: "apiKey",
          apiKeyConfigured: true,
          clearApiKey: false,
          sourceProviderId: "primary",
          officialAccount: false,
          supportsRemoteCompaction: false,
          supportsNativeWebSearch: false,
          supportsAutoReview: false,
        },
        {
          id: "backup",
          name: "备用中转 (Claude)",
          shortName: "备",
          baseUrl: previewEndpoints.backup,
          apiKey: "preview-route-backup-key",
          upstreamProtocol: "openaiChatCompletions",
          authMode: "apiKey",
          apiKeyConfigured: true,
          clearApiKey: false,
          sourceProviderId: "backup",
          officialAccount: false,
          supportsRemoteCompaction: false,
          supportsNativeWebSearch: false,
          supportsAutoReview: false,
        },
    ];
    let previewConfig: Config = {
      settingsRevision: 0,
      webhook: {
        channels: [
          {
            id: "preview-feishu",
            kind: "feishu" as const,
            enabled: true,
            url: previewEndpoints.feishu,
            urlConfigured: true,
            clearUrl: false,
            botToken: "",
            botTokenConfigured: false,
            clearBotToken: false,
            contextToken: "",
            contextTokenConfigured: false,
            clearContextToken: false,
            chatId: "",
          },
          {
            id: "preview-wecom",
            kind: "wecom" as const,
            enabled: true,
            url: previewEndpoints.wecom,
            urlConfigured: true,
            clearUrl: false,
            botToken: "",
            botTokenConfigured: false,
            clearBotToken: false,
            contextToken: "",
            contextTokenConfigured: false,
            clearContextToken: false,
            chatId: "",
          },
          {
            id: "preview-telegram",
            kind: "telegram" as const,
            enabled: false,
            url: "",
            urlConfigured: false,
            clearUrl: false,
            botToken: "",
            botTokenConfigured: true,
            clearBotToken: false,
            contextToken: "",
            contextTokenConfigured: false,
            clearContextToken: false,
            chatId: "preview-chat-id",
          },
          {
            id: "preview-ntfy",
            kind: "ntfy" as const,
            enabled: true,
            url: previewEndpoints.ntfy,
            urlConfigured: true,
            clearUrl: false,
            botToken: "",
            botTokenConfigured: false,
            clearBotToken: false,
            contextToken: "",
            contextTokenConfigured: false,
            clearContextToken: false,
            chatId: "preview-ntfy-topic",
          },
        ],
      },
      promptOptimization: {
        enabled: true,
        mode: "currentProvider",
        baseUrl: previewEndpoints.primary,
        apiKey: "preview-prompt-optimization-key",
        apiKeyConfigured: true,
        clearApiKey: false,
        model: "provider-fast-coder",
        upstreamProtocol: "openaiResponses",
        instruction: "",
        credentialsReadyByMode: { officialAccount: true, currentProvider: true },
      },
      codexAppPath: "/Applications/ChatGPT.app",
      userScripts: [],
      selectedModelsByProvider: {
        primary: ["provider-fast-coder", "claude-sonnet-4-5"],
        backup: ["claude-sonnet-4-5", "claude-opus-4-1"],
      },
      supports1MContextByProvider: {},
      modelContextByProvider: {},
      manualThirdPartyModelsByProvider: {
        primary: ["provider-fast-coder"],
      },
      declaredOfficialModelsByProvider: {} as Record<string, string[]>,
      upstreamModelsByProvider: {
        primary: previewUpstreamModels,
        backup: ["claude-sonnet-4-5", "claude-opus-4-1"],
      },
      defaultModel: "provider-fast-coder",
      slimCodexPet: true,
      gpuLaunchMode: "off" as const,
      codexLaunchProxy: "",
      fastContextTools: false,
      subagentOptimization: false,
      scopeGuard: false,
      subagentModel: "gpt-5.6-terra",
      subagentReasoningEffort: "medium",
      subagentRoles: {
        codey_explorer: { enabled: true, model: "gpt-5.6-sol", reasoningEffort: "medium" },
        codey_worker: { enabled: true, model: "provider-fast-coder", reasoningEffort: "medium" },
        codey_reviewer: {
          enabled: true,
          model: "claude-sonnet-4-5",
          reasoningEffort: "high",
        },
        default: { enabled: true, model: "gpt-5.6-sol", reasoningEffort: "medium" },
      },
      hideFullAccessWarning: false,
      showAccountUsageInHeader: true,
      quotaUnlockEnabled: true,
      cacheValidMinutes: 30,
      // ?channelFallback=1 预览所选渠道已从用户配置中删除时的回退提示。
      selectedChannelId: channelFallbackPreview ? "provider:removed" : null,
      defaultModelsByChannel: {},
    };
    let previewModelState: ModelState = {
      officialModels: previewOfficialModels.map((model) => ({
        ...model,
        supported: includesModelId(previewUpstreamModels, model.slug),
      })),
      officialModelIds: previewOfficialModels.map((model) => model.slug),
      thirdPartyModels: ["provider-fast-coder", "claude-sonnet-4-5"],
      manualThirdPartyModels: ["provider-fast-coder"],
      upstreamModels: previewUpstreamModels,
      defaultModel: "gpt-5.6-sol",
    };
    const routeProviderId = (profile: PreviewProfile) =>
      profile.sourceProviderId || profile.id;
    const activePreviewProfile = () =>
      previewRoutes.find(
        (profile) => profile.id === previewActiveProfileId,
      ) || previewRoutes[0];
    const previewProviderStatus = (): ProviderStatus => {
      const profile = activePreviewProfile();
      return {
        changed: false,
        provider: {
          id: profile ? routeProviderId(profile) : "openai",
          name: profile?.name || "OpenAI 官方直登",
          official: profile?.authMode === "officialAccount",
          baseUrl: profile?.baseUrl || "",
        },
      };
    };
    const previewCurrentProviderSnapshot = () => {
      const profile = activePreviewProfile();
      const id = profile ? routeProviderId(profile) : "openai";
      // 没有有效所选渠道时省略 channelId，不发 null。
      const selected = previewConfig.selectedChannelId;
      const channelId = previewChannelCatalog().some((entry) => entry.id === selected && entry.available)
        ? selected
        : null;
      return {
        id,
        baseUrl: (profile?.baseUrl || "").replace(/\/+$/, ""),
        wireApi: "responses",
        usesOfficialAccountAuth: profile?.authMode === "officialAccount",
        ownershipKey: id,
        ...(channelId ? { channelId } : {}),
      };
    };
    const CHANNEL_FALLBACK_NOTICE = "所选渠道已不可用，已回退到用户配置的默认 provider。";
    const channelVersionConflictMessage = "Codey 设置已被其他操作更新，请刷新后重试";
    // 预览用的渠道目录：两个 provider、一个缺少密钥的 provider、官方账号和一个无法选择的官方占位。
    // 预览账号库：账号摘要不含任何凭据，每个账号对应一个官方渠道。
    let previewAccounts: OfficialAccount[] = [
      { id: "preview-account", accountId: "acct-preview-plus", addedAt: 1_760_000_000, invalid: false, isDefault: false, email: "plus@example.invalid", planType: "plus", lastRefresh: "2026-10-27T08:00:00Z" },
      { id: "preview-pro", accountId: "acct-preview-pro", addedAt: 1_760_100_000, invalid: false, isDefault: false, email: "pro@example.invalid", planType: "prolite" },
      ...(officialInvalidPreview
        ? [{ id: "preview-invalid", accountId: "acct-preview-invalid", addedAt: 1_760_200_000, invalid: true, isDefault: false, email: "expired-login-with-a-rather-long-address@example.invalid", planType: "pro" }]
        : []),
    ];
    let previewCurrentAccountId: string | null = "preview-account";
    // Codex 当前登录的账号；从账号库移除后仍可再次导入。
    let previewCodexLogin: OfficialAccount = previewAccounts[0];
    let previewUsageGeneration = 0;
    const previewUsageGenerations = new Map<string, number>();
    const previewLogins = new Map<string, number>();
    const previewLoginState = (loginId: string) => `preview-state-${loginId}`;
    const addPreviewBrowserAccount = () => {
      const n = previewAccounts.length + 1;
      return upsertPreviewAccount({ id: `preview-browser-${n}`, accountId: `acct-browser-${n}`, addedAt: Math.floor(Date.now() / 1000), invalid: false, isDefault: false, email: `browser${n}@example.invalid`, planType: "pro" });
    };
    const previewSwitchDisabledReason = officialSwitchDisabledPreview
      ? "Codex 凭据存储不是 file 模式，不能导入当前登录或切换官方账号"
      : null;
    const previewAccountsPayload = (extra: Record<string, unknown> = {}) => ({
      status: "ok",
      accounts: previewAccounts.map((account) => ({ ...account, isDefault: account.id === previewCurrentAccountId })),
      defaultAccountId: previewAccounts.some((account) => account.id === previewCurrentAccountId) ? previewCurrentAccountId : null,
      officialAccountAvailable: previewCurrentAccountId !== null,
      officialAccountStatus: previewCurrentAccountId !== null ? "authenticated" : "unauthenticated",
      switchDisabledReason: previewSwitchDisabledReason,
      ...extra,
    });
    const upsertPreviewAccount = (account: OfficialAccount) => {
      previewAccounts = [...previewAccounts.filter((item) => item.id !== account.id), account];
      return previewAccountsPayload({ accountId: account.id });
    };
    const previewChannelCatalog = () => [
      { id: "provider:primary", kind: "provider", providerId: "primary", displayName: "主中转", available: true, unavailableReason: null, modelOptions: previewConfig.upstreamModelsByProvider.primary },
      { id: "provider:backup", kind: "provider", providerId: "backup", displayName: "备用中转 (Claude)", available: true, unavailableReason: null, modelOptions: previewConfig.upstreamModelsByProvider.backup },
      { id: "provider:offline", kind: "provider", providerId: "offline", displayName: "离线中转", available: false, unavailableReason: "环境变量 OFFLINE_API_KEY 未设置", modelOptions: [] as string[] },
      ...previewAccounts.map((account) => ({
        // 与后端一致：凭据存储不是 file 模式时官方渠道不可用。
        id: `official:${account.id}`, kind: "official" as const, providerId: "openai", displayName: account.email ?? account.accountId,
        available: previewSwitchDisabledReason === null, unavailableReason: previewSwitchDisabledReason,
        modelOptions: previewOfficialModels.map((model) => model.slug),
      })),
      { id: "official:unavailable", kind: "official", providerId: "openai", displayName: "官方账号（未登录）", available: false, unavailableReason: "没有可用的官方账号登录", modelOptions: [] as string[] },
    ] as const;
    // 与后端一致：切换使用的模型依次取渠道默认模型、全局默认模型、Codex 配置的顶层 model。
    const previewSwitchModel = (channelId: string) => {
      const sources = [
        ["channel", previewConfig.defaultModelsByChannel[channelId]],
        ["global", previewConfig.defaultModel],
        ["codex-config", previewCodexConfigModel],
      ] as const;
      for (const [source, candidate] of sources) {
        const model = candidate?.trim();
        if (model) return { switchModel: model, switchModelSource: source };
      }
      return { switchModel: null, switchModelSource: null };
    };
    // 预览里“正在运行的 Codex”所用的渠道与模型，重启后与当前渠道对齐。
    const previewChannelRunKey = () => {
      const list = previewChannelList();
      const current = list.channels.find((entry) => entry.current);
      return `${current?.id ?? ""}|${current?.switchModel ?? ""}`;
    };
    let previewChannelRunning = "";
    const previewChannelList = (): ChannelList => {
      const selected = previewConfig.selectedChannelId;
      const catalog = previewChannelCatalog();
      const found = catalog.find((entry) => entry.id === selected);
      const effective = found ?? catalog[0];
      const channels: ChannelEntry[] = catalog.map((entry) => ({
        ...entry,
        modelOptions: [...entry.modelOptions],
        defaultModel: previewConfig.defaultModelsByChannel[entry.id] ?? null,
        ...previewSwitchModel(entry.id),
        current: entry.id === effective.id,
      }));
      return {
        channels,
        selectedChannelId: selected,
        effectiveProviderId: effective.providerId,
        notice: selected !== null && !found ? CHANNEL_FALLBACK_NOTICE : null,
      };
    };
    previewChannelRunning = previewChannelRunKey();
    const channelRestartRequired = () => previewChannelRunKey() !== previewChannelRunning;
    const previewChannelMutationResult = () => ({
      status: "ok",
      channelList: previewChannelList(),
      settingsRevision: previewConfig.settingsRevision,
      restartRequired: channelRestartRequired(),
    });
    const previewModelStateForProfile = (profile: PreviewProfile): ModelState => {
      const providerId = routeProviderId(profile);
      const official = profile.authMode === "officialAccount";
      const upstream = previewConfig.upstreamModelsByProvider[providerId] || [];
      const selected = previewConfig.selectedModelsByProvider[providerId] || [];
      const manual = previewConfig.manualThirdPartyModelsByProvider[providerId] || [];
      const selectableOfficial = previewOfficialModels.filter(
        (model) => official && (selected.length === 0 || includesModelId(selected, model.slug)),
      );
      const thirdPartyModels = official ? [] : selected;
      const requestedDefault = previewConfig.defaultModel;
      const defaultModel =
        [
          ...selectableOfficial.map((model) => model.slug),
          ...thirdPartyModels,
        ].find(
          (model) =>
            Boolean(requestedDefault) &&
            modelIdsEqual(model, requestedDefault),
        ) ||
        selectableOfficial[0]?.slug ||
        thirdPartyModels[0] ||
        "";
      return {
        officialModels: official ? previewOfficialModels.map((model) => ({
          ...model,
          supported: selected.length === 0 || includesModelId(selected, model.slug),
        })) : [],
        officialModelIds: previewOfficialModels.map((model) => model.slug),
        thirdPartyModels,
        manualThirdPartyModels: manual.filter((model) =>
          includesModelId(thirdPartyModels, model),
        ),
        upstreamModels: official ? [] : upstream,
        defaultModel,
      };
    };
    const refreshPreviewModelState = () => {
      const profile = activePreviewProfile();
      if (profile) previewModelState = previewModelStateForProfile(profile);
    };
    const previewRouteRequestLogs = Array.from({ length: 47 }, (_, index) => {
      const primary = index % 3 !== 1;
      const failed = index % 9 === 4;
      const protocol = (["sse", "ws", "http"] as const)[index % 3];
      const inputTokens = 1_200 + index * 137;
      const outputTokens = failed ? undefined : 240 + index * 29;
      const cachedInputTokens = index % 4 === 0 ? 640 + index * 11 : undefined;
      const codexSessionIsParent = index % 8 === 0;
      return {
        requestId: `preview-request-${String(index + 1).padStart(4, "0")}`,
        traceId: `preview-trace-${String(index + 1).padStart(4, "0")}`,
        codexSessionId: index % 10 === 9
          ? null
          : `preview-${codexSessionIsParent ? "parent-" : ""}session-${String(index + 1).padStart(4, "0")}`,
        codexSessionIsParent,
        timestampUnixMs: Date.now() - index * 83_000,
        provider: primary ? "primary" : "backup",
        providerName: primary ? "主力代理 (ChatGPT)" : "备用中转 (Claude)",
        requestedModel: primary ? "provider-fast-coder" : "claude-sonnet-4-5",
        model: primary ? "provider-fast-coder" : "claude-sonnet-4-5",
        reasoningEffort: (["low", "medium", "high"] as const)[index % 3],
        thinkingBudgetTokens: undefined,
        ttftMs: failed ? undefined : 190 + index * 13,
        routerPreUpstreamMs: failed ? undefined : 12 + index,
        upstreamFirstByteMs: failed ? undefined : 190 + index * 13,
        downstreamFirstContentMs: failed ? undefined : 215 + index * 14,
        upstreamHeaderMs: 120 + index * 8,
        totalDurationMs: failed ? 1_640 + index * 31 : 2_350 + index * 91,
        queueDelayMs: index % 5,
        inputTokens,
        outputTokens,
        cachedInputTokens,
        cacheCreationInputTokens: undefined,
        reasoningOutputTokens: outputTokens ? Math.floor(outputTokens / 4) : undefined,
        totalTokens: outputTokens == null ? inputTokens : inputTokens + outputTokens,
        usageReported: !failed,
        usageUnavailableReason: failed ? "upstream_error" : undefined,
        requestProtocol: protocol,
        upstreamTransport: protocol === "ws" ? "ws" : "http",
        requestKind: "responses",
        status: failed ? "failed" : "succeeded",
        statusCode: failed ? 502 : 200,
        upstreamStatusCode: failed ? 429 : 200,
        errorCode: failed ? "upstream_rate_limited" : undefined,
        upstreamErrorSummary: failed
          ? "供应商额度不足，请稍后重试或切换备用线路（代码：rate_limit_exceeded）"
          : undefined,
        completionReason: failed ? undefined : "completed",
        fallbackCount: failed ? 1 : 0,
        fallbackReason: failed ? "rate_limited" : undefined,
        upstreamAuthority: primary ? "primary.example.invalid" : "backup.example.invalid",
        upstreamRequestId: `upstream-preview-${index + 1}`,
        upstreamProtocol: primary ? "openaiResponses" : "openaiChatCompletions",
        protocolBridge: primary ? undefined : "chat_completions_to_responses",
        firstByteSource: protocol === "http" ? "headers" : "stream",
        subagent: index % 6 === 0,
      };
    });

    const extensionsPreview = createCodexExtensionsPreview(previewClientPlatform);

    window.__codeyInvokeApi = async (command, args) => {
      // 粘贴的凭据不进日志。
      console.log(`[Mock API Call] ${command}`, args && "credential" in args ? { ...args, credential: "[已隐藏]" } : args);
      // Wait a tiny bit to simulate network delay
      await new Promise((resolve) => setTimeout(resolve, 300));

      if (command === "codex_extensions") return extensionsPreview(args?.request as Record<string, unknown>);

      if (command === "subagent_runtime_overview") {
        const constraints = "C:\\Users\\preview\\.codey\\codex-constraints";
        const hookOverrides = [
          { label: "开启 Codex 钩子功能", key: "features.hooks", value: "true" },
          { label: "注册 Codey 钩子", key: "hooks", value: "内联定义，不写入 hooks.json" },
        ];
        const roleIds = ["codey_explorer", "codey_worker", "codey_reviewer", "default"] as const;
        return {
          status: "ok",
          platformSupported: true,
          saved: {
            subagentOptimization: previewConfig.subagentOptimization,
            scopeGuard: previewConfig.scopeGuard,
            roles: previewConfig.subagentRoles,
          },
          master: [
            {
              id: "root-guidance",
              title: "主代理指导",
              description: "告诉主代理何时派生子代理、如何写任务和如何验收。追加在 Codex 配置里已有的主代理指令之后。",
              channel: "override",
              destination: null,
              template: { path: `${constraints}\\root-instructions.md`, exists: true },
              overrides: [{ label: "主代理指令（追加）", key: "developer_instructions", value: null }],
              events: [],
              content: { format: "markdown", reader: "codex", text: "## 子代理使用\n\n- 范围宽、可并行或需要专门证据时才委派。\n" },
              error: null,
            },
            {
              id: "codex-agent-settings",
              title: "Codex 子代理设置",
              description: "打开 Codex 的子代理功能，并设定等待时长和派生方式。只在本次启动生效，不改写你的 Codex 配置文件。",
              channel: "override",
              destination: null,
              template: null,
              overrides: [
                { label: "开启 Codex 子代理", key: "agents.enabled", value: "true" },
                { label: "每个会话同时运行的子代理上限", key: "agents.max_concurrent_threads_per_session", value: "沿用 Codex 配置；未设置时为 3" },
              ],
              events: [],
              content: null,
              error: null,
            },
          ],
          roles: roleIds.map((id) => {
            const selection = previewConfig.subagentRoles[id];
            const destination = id === "default" ? `${constraints}\\runtime\\default-agent.toml` : `${constraints}\\runtime\\agents\\${id}.toml`;
            return {
              id,
              destination,
              template: { path: id === "default" ? `${constraints}\\subagent.toml` : `${constraints}\\agents\\${id}.toml`, exists: id === "codey_worker" },
              overrides: [
                { label: "注册角色配置文件", key: `agents.${id}.config_file`, value: destination },
                { label: "角色说明", key: `agents.${id}.description`, value: "预览用的角色说明" },
              ],
              model: selection?.model ?? previewConfig.subagentModel,
              reasoningEffort: selection?.reasoningEffort ?? previewConfig.subagentReasoningEffort,
              content: { format: "toml", reader: "codex", text: `name = "${id}"\nmodel = "${selection?.model ?? previewConfig.subagentModel}"\n` },
              error: null,
            };
          }),
          scopeGuard: [
            {
              id: "scope-guard-root",
              title: "主会话规则",
              description: "钩子把规则作为附加上下文交给主代理。",
              channel: "hook",
              destination: null,
              template: null,
              overrides: hookOverrides,
              events: [{ event: "SessionStart", name: "会话开始时", purpose: "新建、清空和压缩后的主会话开始时注入完整规则。" }],
              content: { format: "markdown", reader: "codex", text: "# 适度原则\n\n不为不会发生的情况添加兼容层、兜底代码或重复检查。\n" },
              error: null,
            },
          ],
          gate: {
            items: [
              {
                id: "gate-hooks",
                title: "门禁钩子",
                description: "每个事件都调用 Codey 检查程序，按下方门禁规则放行或拦截。",
                channel: "hook",
                destination: null,
                template: null,
                overrides: hookOverrides,
                events: [
                  { event: "PreToolUse", name: "调用工具前", purpose: "检查子代理的派生、身份和并发上限。" },
                  { event: "SubagentStop", name: "子代理停止时", purpose: "结算子代理的活动状态，释放其占用。" },
                ],
                content: null,
                error: null,
              },
              {
                id: "runtime-policy",
                title: "子代理身份记录",
                description: "记录本次启动启用的角色、模型、思考强度和角色配置文件的校验值，门禁据此核对子代理身份。",
                channel: "file",
                destination: "C:\\Users\\preview\\.codex\\codey-subagent-gate-v3\\runtime-subagent-policy.json",
                template: null,
                overrides: [],
                events: [],
                content: { format: "json", reader: "codey", text: "{\n  \"schemaVersion\": 2\n}" },
                error: null,
              },
            ],
            concurrency: { limit: 2 },
            rules: {
              source: "builtin",
              path: null,
              items: [
                {
                  id: "join-before-answer",
                  explanation: "主代理必须等所有子代理汇合后再给出最终答复。",
                  definition: "{\n  \"id\": \"join-before-answer\"\n}",
                },
              ],
            },
          },
        };
      }

      if (command === "load_codey_config") {
        return {
          config: previewConfig,
          modelState: previewModelState,
          startupError: undefined,
          providerStatus: previewProviderStatus(),
          currentProviderSnapshot: previewCurrentProviderSnapshot(),
          fastContextToolsStatus: {
            userConfigured: false,
            detectionFailed: false,
          },
        };
      }
      if (
        command === "plugin_marketplace_status" ||
        command === "repair_plugin_marketplace"
      ) {
        return {
          status: "ready",
          needsRepair: false,
          officialMarketplace: true,
          remoteMarketplace: true,
          remoteRegistered: true,
          managedConfigCompatible: true,
        };
      }
      if (command === "runtime_status") {
        const activeNotificationChannelCount =
          previewConfig.webhook.channels.filter(
            (channel) =>
              channel.enabled &&
              (channel.kind === "telegram" || channel.kind === "wechatClaw"
                ? channel.botTokenConfigured &&
                  Boolean(channel.chatId.trim()) &&
                  (channel.kind !== "wechatClaw" ||
                    (channel.sessionStatus !== "expired" &&
                      channel.urlConfigured &&
                      channel.contextTokenConfigured))
                : channel.kind === "ntfy"
                  ? channel.urlConfigured && !validateNtfyTopic(channel.chatId)
                  : channel.urlConfigured),
          ).length;
        const configApply = previewConfigApply;
        if (previewConfigApply?.state === "pending") {
          previewConfigApply = { revision: previewConfigApply.revision, state: "applied" };
        }
        return {
          configApply,
          running: true,
          appVersion: "0.2.0",
          codeyLaunchId: previewLaunchId,
          codexAppVersion: "26.601.21317",
          clientPlatform: previewClientPlatform,
          restartRequired: channelRestartRequired(),
          restartInProgress: false,
          channelNotice: previewChannelList().notice,
          activeProfileId: previewActiveProfileId,
          activeProfileName:
            previewRoutes.find(
              (p) => p.id === previewActiveProfileId,
            )?.name || "未命名代理",
          codexAppPath: previewConfig.codexAppPath,
          maintenance: {
            sessionStatus: "ready",
            sessionFilesFixed: 3,
            sqliteRowsUpdated: 7,
            ghostTasksPruned: 2,
            performanceStatus: "ready",
            performanceDetail: "Codex 启动成功",
          },
          injectionScripts: [
            {
              id: "bridge-helpers",
              name: "桥接辅助",
              source: "builtin",
              visibility: "internal",
              status: "effective",
              detail: "桥接函数可调用",
            },
            {
              id: "model-whitelist",
              name: "模型白名单",
              source: "builtin",
              visibility: "internal",
              status: "effective",
              detail: "模型目录已加载（5 个模型）",
            },
            {
              id: "pet-control-shield",
              name: "宠物控制精简",
              source: "builtin",
              visibility: "feature",
              status: "effective",
              detail: "宠物控制精简已启用",
            },
            {
              id: "security-warning-shield",
              name: "安全提示控制",
              source: "builtin",
              visibility: "feature",
              status: "inactive",
              detail: "控制器已就绪，当前屏蔽策略关闭",
            },
            {
              id: "settings-overlay-loader",
              name: "配置面板加载器",
              source: "builtin",
              visibility: "internal",
              status: "effective",
              detail: "配置面板按需加载器可用",
            },
            {
              id: "renderer-controls",
              name: "渲染器控制",
              source: "builtin",
              visibility: "internal",
              status: "effective",
              detail: "渲染器控制与按需加载 API 可用",
            },
          ],
          fastContextToolsActive: previewConfig.fastContextTools,
          subagentOptimizationActive: previewConfig.subagentOptimization,
          notificationChannelsActive: activeNotificationChannelCount > 0,
          activeNotificationChannelCount,
        };
      }
      if (command === "query_route_request_logs") {
        const page = Math.max(1, Number(args.page) || 1);
        const pageSize = Math.min(100, Math.max(1, Number(args.pageSize) || 20));
        const search = String(args.search || "").trim().toLocaleLowerCase();
        const provider = String(args.provider || "");
        const model = String(args.model || "");
        const status = String(args.status || "");
        const protocol = String(args.protocol || "");
        const filtered = previewRouteRequestLogs.filter((item) => {
          if (provider && item.provider !== provider && item.providerName !== provider) return false;
          if (model && item.model !== model && item.requestedModel !== model) return false;
          if (status && item.status !== status) return false;
          if (protocol && item.requestProtocol !== protocol) return false;
          if (!search) return true;
          return [
            item.requestId,
            item.traceId,
            item.codexSessionId,
            item.provider,
            item.providerName,
            item.model,
            item.upstreamAuthority,
            item.upstreamErrorSummary,
          ].some((value) => value?.toLocaleLowerCase().includes(search));
        });
        const totalPages = Math.ceil(filtered.length / pageSize);
        return {
          status: "ok",
          backend: "sqlite",
          queryable: true,
          page,
          pageSize,
          total: filtered.length,
          totalPages,
          items: filtered.slice((page - 1) * pageSize, page * pageSize),
        };
      }
      if (command === "clear_route_request_logs") {
        const hadLogs = previewRouteRequestLogs.length > 0;
        previewRouteRequestLogs.length = 0;
        return {
          status: "ok",
          removedFileCount: hadLogs ? 1 : 0,
          removedFiles: hadLogs ? ["route-requests.sqlite3"] : [],
          recordingEnabled: true,
          recordingActive: true,
          recordingRestarted: true,
        };
      }
      if (command === "save_codey_config") {
        const incoming = args.config as Config;
        previewConfig = {
          ...incoming,
          promptOptimization: {
            ...incoming.promptOptimization,
            apiKey: incoming.promptOptimization.clearApiKey
              ? ""
              : incoming.promptOptimization.apiKey,
            apiKeyConfigured:
              !incoming.promptOptimization.clearApiKey &&
              Boolean(incoming.promptOptimization.apiKey.trim()),
            clearApiKey: false,
          },
          settingsRevision: previewConfig.settingsRevision + 1,
          // 普通保存不改渠道字段，渠道变更走专用命令。
          selectedChannelId: previewConfig.selectedChannelId,
          defaultModelsByChannel: previewConfig.defaultModelsByChannel,
        };
        refreshPreviewModelState();
        previewConfigApply = {
          revision: (previewConfigApply?.revision ?? 0) + 1,
          state: "pending",
        };
        return {
          config: previewConfig,
          configApply: previewConfigApply,
          modelState: previewModelState,
          providerStatus: previewProviderStatus(),
          currentProviderSnapshot: previewCurrentProviderSnapshot(),
          fastContextToolsStatus: {
            userConfigured: false,
            detectionFailed: false,
          },
          restartRequired: false,
        };
      }
      if (OFFICIAL_ACCOUNT_COMMANDS.has(command)) {
        const failed = (message: string) => ({ status: "failed", message });
        const stringArgument = (name: string) =>
          typeof args[name] === "string" && args[name].trim() ? args[name] : null;
        if (command === "list_official_accounts") return previewAccountsPayload();
        if (command === "import_current_codex_login") {
          if (previewSwitchDisabledReason) return failed(previewSwitchDisabledReason);
          if (previewCurrentAccountId === null) return failed("当前 Codex 没有官方登录");
          return upsertPreviewAccount({ ...previewCodexLogin, lastRefresh: new Date().toISOString() });
        }
        if (command === "import_official_account_credential") {
          if (typeof args.credential !== "string") return failed("缺少参数：credential");
          const input = args.credential.trim();
          if (!input) return failed("请粘贴刷新令牌或 OAuth JSON");
          let accountId = `acct-pasted-${previewAccounts.length + 1}`;
          if (/^[{["]/.test(input)) {
            let value: unknown;
            try { value = JSON.parse(input); } catch { return failed("OAuth JSON 格式无效"); }
            if (!value || typeof value !== "object" || Array.isArray(value)) return failed("OAuth JSON 必须是对象");
            const tokens = ((value as { tokens?: Record<string, unknown> }).tokens ?? value) as Record<string, unknown>;
            if (typeof tokens.access_token !== "string" && typeof tokens.refresh_token !== "string") {
              return failed("OAuth JSON 缺少访问令牌或刷新令牌");
            }
            if (typeof tokens.access_token === "string") {
              if (typeof tokens.account_id !== "string") return failed("官方账号缺少 tokens.account_id");
              accountId = tokens.account_id;
            }
          } else if (input.length < 20 || /\s/.test(input) || input.startsWith("sk-") || input.split(".").length === 3) {
            return failed("刷新令牌格式无效");
          }
          return upsertPreviewAccount({ id: `preview-${accountId}`, accountId, addedAt: Math.floor(Date.now() / 1000), invalid: false, isDefault: false, email: `${accountId}@example.invalid`, planType: "free" });
        }
        if (command === "export_official_account_credential") {
          const accountId = stringArgument("accountId");
          if (!accountId) return failed("缺少参数：accountId");
          const account = previewAccounts.find((item) => item.id === accountId);
          if (!account) return failed("未找到要导出的官方账号");
          const content = JSON.stringify({
            email: account.email,
            accountId: account.accountId,
            planType: account.planType,
            auth: {
              auth_mode: "chatgpt",
              tokens: {
                access_token: `preview-access-${account.id}`,
                refresh_token: `preview-refresh-${account.id}`,
                account_id: account.accountId,
              },
            },
          }, null, 2);
          return { status: "ok", fileName: `codey-official-${account.id}.json`, content };
        }
        if (command === "start_official_account_login") {
          // 与后端一致：开始新的登录会取消之前的登录会话。
          previewLogins.clear();
          const loginId = `preview-login-${Date.now()}`;
          previewLogins.set(loginId, 0);
          return {
            status: "wait",
            loginId,
            authUrl: `https://auth.example.invalid/oauth/authorize?preview=1&state=${previewLoginState(loginId)}`,
            browserOpened: officialBrowserPreview,
            callbackListening: officialCallbackPreview,
            callbackError: officialCallbackPreview ? null : "登录回调端口 127.0.0.1:1455 已被其他程序占用，无法自动完成登录",
          };
        }
        if (command === "poll_official_account_login") {
          const loginId = stringArgument("loginId");
          if (!loginId) return failed("缺少参数：loginId");
          const polls = previewLogins.get(loginId);
          if (polls === undefined) return { status: "expired", message: "登录已过期或已取消，请重新添加账号" };
          if (polls < 2) {
            previewLogins.set(loginId, polls + 1);
            return { status: "wait" };
          }
          previewLogins.delete(loginId);
          return addPreviewBrowserAccount();
        }
        if (command === "submit_official_account_login_callback") {
          const loginId = stringArgument("loginId");
          if (!loginId) return failed("缺少参数：loginId");
          const callbackUrl = stringArgument("callbackUrl");
          if (!callbackUrl) return failed("请粘贴浏览器地址栏里的完整回调地址");
          if (!previewLogins.has(loginId)) return failed("登录已过期或已结束，请重新添加账号");
          // 回调地址可以是完整地址，也可以只有问号后面的参数。
          const query = callbackUrl.includes("?") ? callbackUrl.slice(callbackUrl.indexOf("?") + 1) : callbackUrl;
          const params = new URLSearchParams(query.split("#")[0]);
          if (params.get("state") !== previewLoginState(loginId)) return failed("回调地址与本次登录不匹配，请复制本次登录后浏览器打开的完整地址");
          if (params.get("error")) return failed("授权被拒绝，请重新开始登录");
          if (!params.get("code")) return failed("回调地址里没有授权码，请复制浏览器地址栏里的完整地址");
          previewLogins.delete(loginId);
          return addPreviewBrowserAccount();
        }
        if (command === "cancel_official_account_login") {
          const loginId = stringArgument("loginId");
          if (!loginId) return failed("缺少参数：loginId");
          previewLogins.delete(loginId);
          return { status: "ok" };
        }
        if (command === "set_default_official_account") {
          const accountId = stringArgument("accountId");
          if (!accountId) return failed("缺少参数：accountId");
          if (previewSwitchDisabledReason) return failed(previewSwitchDisabledReason);
          const target = previewAccounts.find((account) => account.id === accountId);
          if (!target) return failed("找不到官方账号");
          const channelId = `official:${accountId}`;
          // 与后端一致：先用渠道默认模型，再用全局默认模型，再用 Codex 配置的顶层 model；都没有时拒绝切换。
          const model = previewSwitchModel(channelId).switchModel;
          if (!model) return failed("请先为该官方账号设置默认模型：在渠道列表中为它的渠道设置默认模型后再切换");
          const defaultsByChannel = { ...previewConfig.defaultModelsByChannel, [channelId]: model };
          previewConfig = {
            ...previewConfig,
            settingsRevision: previewConfig.settingsRevision + 1,
            selectedChannelId: channelId,
            defaultModelsByChannel: defaultsByChannel,
          };
          previewCurrentAccountId = accountId;
          previewCodexLogin = target;
          return previewAccountsPayload({ accountId, restartRequired: true, settingsRevision: previewConfig.settingsRevision });
        }
        if (command === "remove_official_account") {
          const accountId = stringArgument("accountId");
          if (!accountId) return failed("缺少参数：accountId");
          // 与后端一致：只删除账号库记录，不退出 Codex 登录，也不自动切换其他账号。
          previewAccounts = previewAccounts.filter((account) => account.id !== accountId);
          return previewAccountsPayload();
        }
        if (command === "query_official_account_usage") {
          const accountId = typeof args.accountId === "string" ? args.accountId : previewCurrentAccountId;
          if (!accountId) return { status: "error", message: "当前没有可用的官方账号" };
          const account = previewAccounts.find((item) => item.id === accountId);
          if (!account) return { status: "error", message: "找不到官方账号" };
          previewUsageGeneration += 1;
          previewUsageGenerations.set(accountId, previewUsageGeneration);
          const now = Math.floor(Date.now() / 1000);
          const used = account.planType === "plus" ? 72 : 18;
          const snapshot: OfficialUsageSnapshot = {
            fetchedAt: now,
            planType: account.planType,
            primary: { usedPercent: used, windowMinutes: 300, resetsAt: now + 2 * 3600 },
            secondary: { usedPercent: used / 2, windowMinutes: 10080, resetsAt: now + 3 * 86400 },
          };
          // plus 账号的最近过期时间落在 12 小时内，用来预览过期预警。
          const expiresAt = [now + (account.planType === "plus" ? 6 * 3600 : 5 * 86400), now + 10 * 86400];
          snapshot.resetCredits = { availableCount: 2, nextExpiresAt: expiresAt[0], expiresAt };
          return { ...snapshot, status: "ok", authGeneration: previewUsageGeneration };
        }
        if (command === "query_official_account_subscription") {
          const account = previewAccounts.find((item) => item.id === args.accountId);
          if (!account || account.invalid) return failed("官方账号不可用");
          const days = account.id === previewCurrentAccountId ? 24 : 5;
          return { status: "ok", subscriptionExpiresAt: Math.floor(Date.now() / 1000) + days * 86400 };
        }
        if (command === "store_official_account_usage") {
          if (!("authGeneration" in args)) return failed("缺少参数：authGeneration");
          if (!("snapshot" in args)) return failed("缺少参数：snapshot");
          const accountId = typeof args.accountId === "string" ? args.accountId : previewCurrentAccountId;
          if (!accountId || !previewAccounts.some((account) => account.id === accountId)) return failed("找不到官方账号");
          if (previewUsageGenerations.get(accountId) !== args.authGeneration) {
            return failed(previewUsageGenerations.has(accountId) ? "官方账号状态已变化，忽略旧的额度结果" : "账号额度请求已失效");
          }
          return { status: "ok" };
        }
      }
      if (command === "list_channels") return previewChannelList();
      if (command === "set_channel_default_model" || command === "select_channel") {
        const failed = (message: string) => ({ status: "failed", message });
        // 参数校验与错误文案对齐后端 argument()，包括 serde 的类型错误描述。
        const describe = (value: unknown) =>
          value === null ? "null"
            : typeof value === "string" ? `string "${value}"`
            : typeof value === "boolean" ? `boolean \`${value}\``
            : typeof value === "number" ? (Number.isInteger(value) ? `integer \`${value}\`` : `floating point \`${value}\``)
            : Array.isArray(value) ? "sequence" : "map";
        const argumentError = (name: string, detail: string) => failed(`参数 ${name} 无效：${detail}`);
        if (!("expectedRevision" in args)) return failed("缺少参数：expectedRevision");
        const revision = args.expectedRevision;
        if (typeof revision !== "number" || !Number.isInteger(revision)) {
          return argumentError("expectedRevision", `invalid type: ${describe(revision)}, expected u64`);
        }
        if (revision < 0) {
          return argumentError("expectedRevision", `invalid value: integer \`${revision}\`, expected u64`);
        }
        if (revision !== previewConfig.settingsRevision) {
          return failed(channelVersionConflictMessage);
        }
        if (!("channelId" in args)) return failed("缺少参数：channelId");
        const rawId = args.channelId;
        const setDefault = command === "set_channel_default_model";
        if (typeof rawId !== "string" && !(rawId === null && !setDefault)) {
          return argumentError("channelId", `invalid type: ${describe(rawId)}, expected a string`);
        }
        const channelId = rawId as string | null;
        const entry = previewChannelCatalog().find((candidate) => candidate.id === channelId && candidate.available);
        if (setDefault) {
          if (!("model" in args)) return failed("缺少参数：model");
          if (typeof args.model !== "string") {
            return argumentError("model", `invalid type: ${describe(args.model)}, expected a string`);
          }
          const model = args.model.trim();
          if (!model) return failed("渠道默认模型不能为空");
          if (!entry) return failed("所选渠道不可用");
          previewConfig = {
            ...previewConfig,
            settingsRevision: previewConfig.settingsRevision + 1,
            defaultModelsByChannel: { ...previewConfig.defaultModelsByChannel, [entry.id]: model },
          };
          return previewChannelMutationResult();
        }
        if (channelId !== null) {
          if (!entry) return failed("所选渠道不可用");
          if (!previewSwitchModel(entry.id).switchModel) return failed("请先为渠道设置默认模型");
        }
        previewConfig = {
          ...previewConfig,
          settingsRevision: previewConfig.settingsRevision + 1,
          selectedChannelId: channelId,
        };
        // 与后端一致：选择库内官方账号的渠道会把 Codex 登录切换到该账号。
        const selectedAccount = previewAccounts.find((account) => `official:${account.id}` === channelId);
        if (selectedAccount) {
          previewCurrentAccountId = selectedAccount.id;
          previewCodexLogin = selectedAccount;
        }
        const effectiveProviderId = previewChannelList().effectiveProviderId;
        previewActiveProfileId = previewRoutes.find((profile) => routeProviderId(profile) === effectiveProviderId)?.id
          ?? "primary";
        return previewChannelMutationResult();
      }
      if (command === "sync_current_provider") {
        return {
          config: previewConfig,
          modelState: previewModelState,
          providerStatus: previewProviderStatus(),
          currentProviderSnapshot: previewCurrentProviderSnapshot(),
          restartRequired: false,
        };
      }
      if (command === "fetch_route_models") {
        const expectedRevision = Number(args.expectedRevision);
        if (expectedRevision !== previewConfig.settingsRevision) {
          return {
            status: "failed",
            message: "Codey 设置已被其他操作更新，请重新载入后再操作线路",
          };
        }
        const routeId = String(args.routeId || "");
        const snapshot = previewCurrentProviderSnapshot();
        const route = routeId
          ? previewRoutes.find((profile) => profile.id === routeId)
          : previewRoutes.find((profile) =>
              (profile.sourceProviderId || profile.id) === snapshot.ownershipKey,
            ) || previewRoutes.find((profile) => profile.authMode !== "officialAccount");
        if (!route) return { status: "failed", message: "找不到要同步模型的线路" };
        const providerId = snapshot.ownershipKey || routeProviderId(route);
        const fetchedModels = uniqueModelIds([
          ...previewUpstreamModels,
          ...(providerId === "backup" ? ["claude-sonnet-4-5"] : []),
        ]);
        const supportsAutoReview = includesModelId(
          fetchedModels,
          AUTO_REVIEW_MODEL,
        );
        const models = fetchedModels.filter(
          (model) => !modelIdsEqual(model, AUTO_REVIEW_MODEL),
        );
        previewRoutes = previewRoutes.map((profile) =>
          profile.id === route.id
            ? { ...profile, supportsAutoReview }
            : profile,
        );
        previewConfig = {
          ...previewConfig,
          settingsRevision: previewConfig.settingsRevision + 1,
          upstreamModelsByProvider: {
            ...previewConfig.upstreamModelsByProvider,
            [providerId]: models,
          },
        };
        refreshPreviewModelState();
        return {
          status: "ok",
          config: previewConfig,
          modelState: previewModelState,
          routeModelState: previewModelStateForProfile(route),
          providerStatus: previewProviderStatus(),
          currentProviderSnapshot: previewCurrentProviderSnapshot(),
          models,
          restartRequired: false,
          modelHotReloaded: true,
        };
      }
      if (command === "save_selected_models") {
        const routeId = String(args.routeId || "");
        const targetProfile = previewRoutes.find(
          (profile) => profile.id === routeId,
        ) || activePreviewProfile();
        const providerId = targetProfile ? routeProviderId(targetProfile) : "primary";
        const officialModels = (args.officialModels as string[]) || [];
        const thirdPartyModels = (args.thirdPartyModels as string[]) || [];
        const manualThirdPartyModels = (args.manualThirdPartyModels as string[]) || [];
        const supportsAutoReview =
          typeof args.supportsAutoReview === "boolean"
            ? args.supportsAutoReview
            : targetProfile?.supportsAutoReview === true;
        if (targetProfile) {
          previewRoutes = previewRoutes.map((profile) =>
            profile.id === targetProfile.id
              ? { ...profile, supportsAutoReview }
              : profile,
          );
        }
        const supportedModels = uniqueModelIds([
          ...officialModels,
          ...thirdPartyModels,
        ]).filter((model) => !modelIdsEqual(model, AUTO_REVIEW_MODEL));
        previewConfig = {
          ...previewConfig,
          settingsRevision: previewConfig.settingsRevision + 1,
          selectedModelsByProvider: {
            ...previewConfig.selectedModelsByProvider,
            [providerId]: (targetProfile?.authMode === "officialAccount" ? officialModels : thirdPartyModels).filter(
              (model) => !modelIdsEqual(model, AUTO_REVIEW_MODEL),
            ),
          },
          manualThirdPartyModelsByProvider: {
            ...previewConfig.manualThirdPartyModelsByProvider,
            [providerId]: manualThirdPartyModels.filter(
              (model) => !modelIdsEqual(model, AUTO_REVIEW_MODEL),
            ),
          },
          declaredOfficialModelsByProvider: {
            ...previewConfig.declaredOfficialModelsByProvider,
            [providerId]: [],
          },
          upstreamModelsByProvider: {
            ...previewConfig.upstreamModelsByProvider,
            [providerId]: uniqueModelIds([
              ...(previewConfig.upstreamModelsByProvider[providerId] || []),
              ...supportedModels,
            ]),
          },
        };
        refreshPreviewModelState();
        return {
          status: "ok",
          config: previewConfig,
          modelState: previewModelState,
          restartRequired: false,
          modelHotReloaded: true,
        };
      }
      if (command === "save_default_model") {
        const model = String(args.model || "");
        const routeId = String(args.routeId || "");
        const targetProfile = previewRoutes.find(
          (profile) => profile.id === routeId,
        ) || activePreviewProfile();
        if (!targetProfile) {
          return { status: "failed", message: "找不到要设置默认模型的线路" };
        }
        previewActiveProfileId = targetProfile.id;
        previewConfig = {
          ...previewConfig,
          defaultModel: model,
        };
        if (targetProfile?.id === previewActiveProfileId) {
          previewModelState = { ...previewModelState, defaultModel: model };
        }
        return {
          status: "ok",
          config: previewConfig,
          modelState: previewModelState,
          restartRequired: false,
          modelHotReloaded: true,
        };
      }
      if (command === "save_official_route_models") {
        const routeId = String(args.routeId || "");
        const requestedModels = uniqueModelIds((args.models as string[]) || []);
        const knownModels = new Set(
          ((args.knownOfficialModels as string[]) || previewOfficialModels.map((model) => model.slug)).map(modelKey),
        );
        const models = uniqueModelIds([
          ...requestedModels,
          ...previewOfficialModels.filter((model) =>
            !knownModels.has(modelKey(model.slug))
            && previewModelState.officialModels.find((entry) => modelIdsEqual(entry.slug, model.slug))?.supported !== false,
          ).map((model) => model.slug),
        ]);
        const targetProfile = previewRoutes.find(
          (profile) => profile.id === routeId,
        );
        if (!targetProfile || targetProfile.authMode !== "officialAccount" || models.length === 0) {
          return { status: "failed", message: "官方线路至少需要保留一个模型" };
        }
        const providerId = routeProviderId(targetProfile);
        previewConfig = {
          ...previewConfig,
          selectedModelsByProvider: {
            ...previewConfig.selectedModelsByProvider,
            [providerId]: models,
          },
        };
        const defaultModel = models.find((candidate) =>
          modelIdsEqual(candidate, previewConfig.defaultModel),
        ) || models[0];
        if (!models.some((candidate) =>
          modelIdsEqual(candidate, previewConfig.defaultModel),
        )) {
          previewConfig = {
            ...previewConfig,
            defaultModel: defaultModel,
          };
        }
        if (targetProfile.id === previewActiveProfileId) {
          const selected = new Set(models.map(modelKey));
          previewModelState = {
            ...previewModelState,
            officialModels: previewOfficialModels.map((model) => ({
              ...model,
              supported: selected.has(modelKey(model.slug)),
            })),
            defaultModel,
          };
        }
        return {
          status: "ok",
          config: previewConfig,
          modelState: previewModelState,
          restartRequired: false,
          modelHotReloaded: true,
        };
      }
      if (command === "repair_codex_config") {
        await new Promise((resolve) => setTimeout(resolve, 1800));
        if (configRepairPreview === "failure") throw new Error("预览：无法写入配置目录，已记录错误日志");
        return {
          message: configRepairPreview === "unchanged" ? "Codex 配置检查通过，无需修改" : "Codex 配置已修复",
          configPath: "/preview/.codex/config.toml",
          repaired: configRepairPreview !== "unchanged",
          backupPath: null,
        };
      }
      if (command === "restart_codey") {
        previewChannelRunning = previewChannelRunKey();
        return { status: "restarting" };
      }
      if (command === "codey_router_session_diagnosis") {
        return {
          affectedSessionCount: 0,
          targetProviders: ["openai"],
          lastMigration: null,
        };
      }
      if (command === "migrate_codey_router_sessions") {
        return { status: "migrating" };
      }
      if (command === "test_notification_channel") {
        const channel = args.channel as {
          kind?: string;
          url?: string;
          botToken?: string;
          contextToken?: string;
          chatId?: string;
        } | undefined;
        const configured = channel?.kind === "telegram" || channel?.kind === "wechatClaw"
          ? Boolean(
            channel.botToken?.trim() &&
              channel.chatId?.trim() &&
              (channel.kind !== "wechatClaw" ||
                (channel.url?.trim() && channel.contextToken?.trim())),
          )
          : channel?.kind === "ntfy"
            ? Boolean(channel.url?.trim()) && !validateNtfyTopic(channel.chatId ?? "")
            : Boolean(channel?.url?.trim());
        return configured
          ? { status: "ok", eventId: "preview-notification-test" }
          : { status: "failed", message: "请先完成渠道配置" };
      }
      if (command === "start_wechat_claw_login") {
        return {
          loginId: "preview-wechat-claw-login",
          status: "wait",
          qrCode: "preview-wechat-claw-qr-code",
          qrCodeImageUrl: "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='192' height='192' viewBox='0 0 12 12'%3E%3Crect width='12' height='12' fill='white'/%3E%3Cpath d='M1 1h3v3H1zm7 0h3v3H8zM1 8h3v3H1zm4-4h2v2H5zm1 3h2v2H6zm3 2h2v2H9zM4 8h1v3H4zm5-3h2v1H9z' fill='%231d1d1f'/%3E%3C/svg%3E",
        };
      }
      if (command === "poll_wechat_claw_login") {
        return {
          status: "confirmed",
          baseUrl: "https://ilinkai.weixin.qq.com",
          botToken: "preview-wechat-claw-token",
          recipientId: "preview-user@im.wechat",
          contextToken: "preview-wechat-claw-context",
        };
      }
      if (command === "fetch_prompt_optimization_models") {
        return { models: previewModelState.upstreamModels };
      }
      if (command === "test_prompt_optimization") {
        return {
          status: "ok",
          result: { httpStatus: 200, responsePreview: "preview" },
        };
      }
      if (command === "cancel_storage_cleanup_scan") {
        const scanId = typeof args.scanId === "string" ? args.scanId : "";
        if (scanId) previewStorageCancelledScanIds.add(scanId);
        return { status: "ok" };
      }
      if (command === "scan_storage_cleanup") {
        const scanId =
          typeof args.scanId === "string" && args.scanId
            ? args.scanId
            : `mock-scan-${Date.now()}`;
        previewStorageScanStarts.set(scanId, Date.now());
        await new Promise((resolve) => setTimeout(resolve, PREVIEW_STORAGE_SCAN_MS));
        previewStorageScanStarts.delete(scanId);
        if (previewStorageCancelledScanIds.has(scanId)) {
          return { status: "cancelled", scanId };
        }
        const recommended = [
          previewStorageGroup(
            "database-space", "recommended", "databaseSpace", "Codex 数据库空闲空间",
            `Codex 数据目录（${PREVIEW_CODEX}）`,
            "数据库中已删除记录留下的空闲页，Codex 启用了增量回收但没有及时整理",
            "不删除任何记录，只缩小数据库文件；整理期间 Codex 的写入可能短暂等待",
          ),
          previewStorageGroup(
            "deleted-sessions", "recommended", "deletedSessionData", "已删除会话的残留数据",
            `Codex 数据目录（${PREVIEW_CODEX}）`,
            "会话 ID 已不在 Codex 会话表、桌面端会话列表、会话索引和任何会话正文中，无法再被打开",
            "不影响现有会话；已删除会话遗留的历史记录、模型记录和计划文件一并移除",
          ),
          previewStorageGroup(
            "codex-temp", "recommended", "codexTempFiles", "Codex 运行临时文件",
            `Codex 数据目录（${PREVIEW_CODEX}）`,
            "Codex 进程运行时创建的命令别名与临时 Git 克隆目录，所属进程已退出或超过一天未使用",
            "不影响 Codex 功能，需要时会重新创建",
          ),
          previewStorageGroup(
            "legacy-residues", "recommended", "legacyResidue", "旧版本遗留数据",
            "Codey 配置目录与 Codex 数据目录",
            "早期 Codey 版本创建、当前版本已不再读写的目录与文件，且最近 30 天没有任何写入",
            "不影响当前功能；其中的旧备份无法再通过当前版本恢复",
          ),
          !previewStorageCleanedIds.has("patch-cache") && {
            id: "patch-cache",
            group: "recommended",
            category: "patchCache",
            title: "页面补丁缓存",
            sourceLabel: "页面补丁缓存目录（~/.codex-session-delete/renderer-patch-cache）",
            basis: "Codey 能识别、可按需重建的缓存条目，清理时与后台缓存读写协调",
            impact: "下次访问时重新生成，首次加载可能稍慢",
            count: 18,
            countUnit: "个缓存文件",
            sizeBytes: 12_582_912,
            showSize: true,
            selectable: true,
            defaultSelected: true,
            paths: [
              {
                path: "/Users/demo/.codex-session-delete/renderer-patch-cache/a1b2c3d4e5f60718-24191.589dcc9878.js",
                sizeBytes: 9_437_184,
              },
              {
                path: "/Users/demo/.codex-session-delete/renderer-patch-cache/a1b2c3d4e5f60718-asset-scan.json",
                sizeBytes: 3_145_728,
              },
            ],
            pathsTruncatedCount: 16,
          },
          !previewStorageCleanedIds.has("session-transfers") && {
            id: "session-transfers",
            group: "recommended",
            category: "sessionTransfers",
            title: "会话导入和导出暂存文件",
            sourceLabel: "会话传输目录（~/.codex/tmp/codey-session-transfers）",
            basis: "位于专用传输目录的已知 .part 文件，距最后修改至少 6 小时，且确认传输已结束",
            impact: "清掉残片，保留原始会话和用户已导出的文件",
            count: 1,
            countUnit: "个文件",
            sizeBytes: 4_194_304,
            showSize: true,
            selectable: true,
            defaultSelected: true,
            paths: [
              {
                path: "/Users/demo/.codex/tmp/codey-session-transfers/export-0192b8a0-1111-7000-8000-000000000001.part",
                sizeBytes: 4_194_304,
              },
            ],
            pathsTruncatedCount: 0,
          },
        ].filter((item): item is Exclude<typeof item, false> => Boolean(item));

        const backupChildren = [
          !previewStorageCleanedIds.has("startup-backup:1732700000000-4102") && {
            id: "startup-backup:1732700000000-4102",
            title: "启动配置备份 · 1732700000000-4102",
            path: "/Users/demo/Library/Application Support/com.Codey.Codey/codex-backups/1732700000000-4102",
            count: 3,
            countUnit: "个文件",
            sizeBytes: 24_576,
            createdAtMs: 1732700000000,
          },
          !previewStorageCleanedIds.has("startup-backup:1732600000000-3980") && {
            id: "startup-backup:1732600000000-3980",
            title: "启动配置备份 · 1732600000000-3980",
            path: "/Users/demo/Library/Application Support/com.Codey.Codey/codex-backups/1732600000000-3980",
            count: 2,
            countUnit: "个文件",
            sizeBytes: 16_384,
            createdAtMs: 1732600000000,
          },
        ].filter((item): item is Exclude<typeof item, false> => Boolean(item));

        const manual = [
          previewStorageGroup(
            "rotated-logs", "manual", "rotatedLogs", "诊断日志历史副本",
            "Codey 状态目录与子代理状态目录",
            "日志写满后轮转出的旧副本，当前正在写入的日志不在其中",
            "失去较早的排障记录，当前日志继续正常写入",
          ),
          previewStorageGroup(
            "codex-caches", "manual", "codexCache", "Codex 远端目录缓存",
            `Codex 数据目录（${PREVIEW_CODEX}）`,
            "Codex 从远端获取的应用与插件目录缓存",
            "支持在线清理；正被读写或占用的缓存会自动保留，其余内容在 Codex 下次使用时重新下载或生成",
          ),
          previewStorageGroup(
            "codex-app-cache", "manual", "codexAppCache", "Codex 应用缓存与旧日志",
            `Codex 应用数据目录（${PREVIEW_APP}）`,
            "Codex 桌面应用的渲染缓存、组件下载缓存、已处理的崩溃报告和 7 天前的日志",
            "支持在线清理；正被 Codex 占用的文件会自动保留，已清理的缓存和产物运行环境按需重建，下次启动或预览可能稍慢",
          ),
          backupChildren.length > 0 && {
            id: "startup-backups",
            group: "manual",
            category: "startupBackups",
            title: "旧启动配置备份",
            sourceLabel: "Codey 启动备份目录（~/Library/Application Support/com.Codey.Codey/codex-backups）",
            basis: "超出最近五份启动备份保留数量，且没有恢复流程引用（Codey 自身的三份滚动配置备份保留原策略）",
            impact: "失去从所选旧副本恢复启动配置的能力",
            count: backupChildren.length,
            countUnit: "份备份",
            sizeBytes: backupChildren.reduce((sum, c) => sum + c.sizeBytes, 0),
            showSize: true,
            selectable: true,
            defaultSelected: false,
            paths: backupChildren.map((c) => ({
              path: c.path,
              sizeBytes: c.sizeBytes,
            })),
            pathsTruncatedCount: 0,
            children: backupChildren,
          },
        ].filter((item): item is Exclude<typeof item, false> => Boolean(item));

        const protectedItems = [
          {
            id: "protected:orphan-session:0",
            group: "protected",
            category: "orphanSessionRollout",
            overridable: true,
            overridableBytes: 184_320,
            title: "未登记的会话 · 帮我整理一下本周的发布日志",
            sourceLabel: "Codex 普通会话目录",
            basis: "会话正文文件里的会话 ID（包括文件名中的所属会话）既不在 Codex 会话表中，也不在会话索引中，Codex 会话列表里看不到它；属于现存会话的历史分段已排除",
            impact: "常见于导入中断、索引损坏或其他工具写入；这可能是该会话唯一的副本，确认不需要后再手动删除",
            count: 1,
            countUnit: "个会话文件",
            sizeBytes: 184_320,
            showSize: true,
            selectable: false,
            defaultSelected: false,
            paths: [
              {
                path: "/Users/demo/.codex/sessions/2026/12/01/rollout-2026-12-01-01930000-0000-7000-8000-000000000888.jsonl",
                sizeBytes: 184_320,
                note: "所属项目：/Users/demo/Desktop/my-app",
              },
            ],
            pathsTruncatedCount: 0,
            sessionMeta: {
              sessionId: "01930000-0000-7000-8000-000000000888",
              project: "/Users/demo/Desktop/my-app",
              lastActiveMs: Date.now() - 3600_000 * 14,
              filePath:
                "/Users/demo/.codex/sessions/2026/12/01/rollout-2026-12-01-01930000-0000-7000-8000-000000000888.jsonl",
              archived: false,
              preview: "帮我整理一下本周的发布日志",
            },
          },
          {
            id: "protected:missing-rollout-index",
            group: "protected",
            category: "missingRolloutIndex",
            title: "会话索引与正文记录不一致",
            sourceLabel: "会话索引（~/.codex/session_index.jsonl）",
            basis: "索引中有条目但找不到对应会话正文，交由现有的启动维护流程核对",
            impact: "按条目数提示，不折算成可释放空间，也不在此页面直接改写索引",
            count: 2,
            countUnit: "条索引",
            sizeBytes: 0,
            showSize: false,
            selectable: false,
            defaultSelected: false,
            paths: [
              {
                path: "/Users/demo/.codex/session_index.jsonl",
                sizeBytes: 0,
                note: "2 条索引缺少磁盘会话正文",
              },
            ],
            pathsTruncatedCount: 0,
          },
        ];

        const recommendedTotalBytes = recommended.reduce((s, i) => s + i.sizeBytes, 0);
        const manualTotalBytes = manual.reduce((s, i) => s + i.sizeBytes, 0);
        const cleanablePaths = [...recommended, ...manual].flatMap((item) => item.paths);
        return {
          status: "ok",
          scanId,
          scannedAtMs: Date.now(),
          codexHome: "/Users/demo/.codex",
          recommended,
          manual,
          protected: protectedItems.filter((item) => !previewStorageCleanedIds.has(item.id)),
          unscannedScopes: [],
          overview: previewStorageOverview(cleanablePaths),
          recommendedTotalBytes,
          cleanableTotalBytes: recommendedTotalBytes + manualTotalBytes,
          protectedTotalBytes: protectedItems.reduce((s, i) => s + (i.showSize ? i.sizeBytes : 0), 0),
        };
      }
      if (command === "get_storage_cleanup_scan_progress") {
        const scanId = typeof args.scanId === "string" ? args.scanId : "";
        const startedAt = previewStorageScanStarts.get(scanId);
        if (startedAt === undefined) return { status: "idle", scanId };
        const total = PREVIEW_STORAGE_STAGES.length;
        const completed = Math.min(total - 1, Math.floor(((Date.now() - startedAt) / PREVIEW_STORAGE_SCAN_MS) * total));
        return {
          status: "running",
          scanId,
          total,
          completed,
          running: [PREVIEW_STORAGE_STAGES[completed], "空间占用统计"].filter((v, i, a) => a.indexOf(v) === i),
        };
      }
      if (command === "execute_storage_cleanup") {
        if (args.confirmed !== true) {
          return { status: "failed", message: "永久删除操作必须经过明确确认" };
        }
        const scanId = typeof args.scanId === "string" ? args.scanId : "mock-scan";
        const selectedItemIds = Array.isArray(args.selectedItemIds)
          ? (args.selectedItemIds as string[])
          : [];
        const sizeLookup: Record<string, { title: string; category: string; bytes: number; path: string }> = {
          "patch-cache": {
            title: "页面补丁缓存",
            category: "patchCache",
            bytes: 12_582_912,
            path: "/Users/demo/.codex-session-delete/renderer-patch-cache",
          },
          "session-transfers": {
            title: "会话导入和导出暂存文件",
            category: "sessionTransfers",
            bytes: 4_194_304,
            path: "/Users/demo/.codex/tmp/codey-session-transfers",
          },
          "startup-backup:1732700000000-4102": {
            title: "旧启动配置备份（1732700000000-4102）",
            category: "startupBackups",
            bytes: 24_576,
            path: "/Users/demo/Library/Application Support/com.Codey.Codey/codex-backups/1732700000000-4102",
          },
          "startup-backup:1732600000000-3980": {
            title: "旧启动配置备份（1732600000000-3980）",
            category: "startupBackups",
            bytes: 16_384,
            path: "/Users/demo/Library/Application Support/com.Codey.Codey/codex-backups/1732600000000-3980",
          },
        };
        if (args.confirmedProtected === true) {
          sizeLookup["protected:orphan-session:0"] = {
            title: "待核对会话正文 · 01930000-0000-7000-8000-000000000888",
            category: "orphanSessionRollout",
            bytes: 184_320,
            path: "/Users/demo/.codex/sessions/2026/12/01",
          };
        }
        for (const [childId, child] of Object.entries(previewStorageChildren)) {
          const [parentId] = childId.split(":");
          sizeLookup[childId] = {
            title: `${({
              "legacy-residues": "旧版本遗留数据",
              "rotated-logs": "诊断日志历史副本",
              "codex-caches": "Codex 远端目录缓存",
              "deleted-sessions": "已删除会话的残留数据",
              "database-space": "Codex 数据库空闲空间",
              "codex-temp": "Codex 运行临时文件",
              "codex-app-cache": "Codex 应用缓存与旧日志",
            } as Record<string, string>)[parentId] ?? parentId} · ${child.title}`,
            category: parentId,
            bytes: child.sizeBytes,
            path: child.path,
          };
        }
        const cleaned = [];
        const skipped = [];
        let actualFreedBytes = 0;
        for (const id of selectedItemIds) {
          if (id === "legacy-residues:session-backups") {
            skipped.push({
              id: `${id}:skipped`,
              category: "legacyResidue",
              title: "旧版本遗留数据 · 旧版会话删除备份",
              freedBytes: 0,
              affectedCount: 1,
              paths: [previewStorageChildren[id].path],
              reason: "扫描后有文件发生变化或新增，这部分已保留",
            });
          }
          const info = sizeLookup[id];
          if (!info) continue;
          previewStorageCleanedIds.add(id);
          actualFreedBytes += info.bytes;
          cleaned.push({
            id,
            category: info.category,
            title: info.title,
            freedBytes: info.bytes,
            affectedCount: 1,
            paths: [info.path],
          });
        }
        return {
          status: "ok",
          scanId,
          actualFreedBytes,
          cleaned,
          skipped,
          failed: [],
        };
      }
      if (command === "reveal_storage_cleanup_path") {
        return { status: "ok" };
      }
      return { status: "ok" };
    };
  }
}

export {};
