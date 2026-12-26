import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type KeyboardEvent as ReactKeyboardEvent,
  type SetStateAction,
} from "react";
import {
  IconBrandGithub,
  IconDeviceFloppy as Save,
  IconGitBranch as GitBranch,
  IconLoader2 as LoaderCircle,
  IconRefresh as RefreshCw,
  IconSettings,
  IconX,
} from "@tabler/icons-react";
import { invoke } from "./api";
import { ModelPickerDialog } from "./AppDialogs";
import { SystemSettingsDialog } from "./SystemSettingsDialog";
import { FeaturePolicyCard, SubagentPolicyCard } from "./FeaturePolicyCard";
import { ModelSection } from "./ModelSection";
import { OperationsPanel } from "./OperationsPanel";
import { PromptOptimizationCard } from "./PromptOptimizationCard";
import {
  getNotificationChannelDefinition,
  NotificationChannelsCard,
} from "./notifications";
import type { NotificationChannel } from "./notifications";
import { errorText, withTimeout } from "./appUtils";
import {
  confirmThroughDialog,
  createChannelController,
  noticeAfterChannelChange,
  type ChannelOutcome,
  type SwitchTarget,
} from "./channels";
import { modelIdsEqual, modelSetting, uniqueModelIds } from "./modelIds";
import { globalDefaultForProvider } from "./modelRoutes";
import { PinnedAnnouncementBanner } from "./PinnedAnnouncementBanner";
import { pinnedAnnouncementFor } from "./pinnedAnnouncement";
import { CodeyBrandMark, SettingsModalShell } from "./SettingsModalShell";
import { SettingsLayout, type SettingsPageId } from "./SettingsLayout";
import { CodexExtensionsPage, type ExtensionTransport } from "./features/codex-extensions";
import { StorageCleanupPage } from "./features/storage-cleanup";
import { useModelSelection } from "./useModelSelection";
import { useRuntimeStatus } from "./useRuntimeStatus";
import {
  configApplyCompletionNotice,
  configApplyNotice,
} from "./configApply";
import {
  applyConfigCommandResult,
  isStaleConfig,
  type ConfigCommandResult,
} from "./configCommandResult";
import {
  ConfigApplyErrorToast,
  NoticeLoadingText,
  NoticeToast,
  useAppNoticeController,
} from "./useAppNotice";
import {
  ConfirmationDialogHost,
  useConfirmationController,
} from "./useConfirmationDialog";
import { useStableEvent } from "./useStableEvent";
import type {
  AppProps,
  ChannelList,
  ConfigApplyStatus,
  CurrentProviderSnapshot,
  ProviderStatus,
  Config,
  Confirmation,
  ModelContextConfig,
  Notice,
  FastContextToolsStatus,
  ModelState,
  OfficialAccountsResult,
  PluginMarketplaceStatus,
  RouterSessionDiagnosis,
  RuntimeStatus,
} from "./App.types";
import { Button } from "./components/ui";

const X = IconX;
const RESTART_INTERRUPTS_TASKS =
  "当前 Codex 客户端将被关闭并由 Codey 自动重新拉起，正在执行的本地任务会被中断。";
const SWITCH_CONFIRMATIONS: Record<SwitchTarget, Omit<Confirmation, "run">> = {
  channel: {
    action: "restart",
    title: "切换渠道并重启 Codex？",
    description: `确认后立即切换渠道，并重启 Codex 使新渠道生效。${RESTART_INTERRUPTS_TASKS}`,
    confirmLabel: "切换并重启",
  },
  "official-account": {
    action: "switch-official-account",
    title: "切换官方账号并重启 Codex？",
    description: `确认后 Codey 会先保存当前账号刷新过的登录，再把 Codex 的登录改写为该账号，并重启 Codex 使新账号生效。${RESTART_INTERRUPTS_TASKS}在之前账号下开始的对话可能无法在新账号下继续。`,
    confirmLabel: "切换并重启",
  },
};
const extensionRequest: ExtensionTransport = (request) => invoke("codex_extensions", { request });
const UNKNOWN_FAST_CONTEXT_TOOLS_STATUS: FastContextToolsStatus = {
  userConfigured: false,
  detectionFailed: true,
};
const CONFIG_LOAD_TIMEOUT_MS = 30_000;

function currentProviderModelState(
  config: Config,
  catalog: ModelState,
  snapshot: CurrentProviderSnapshot,
): ModelState {
  const providerId = snapshot.ownershipKey;
  const selectedModels = uniqueModelIds([
    ...(modelSetting(config.selectedModelsByProvider, providerId) || []),
    ...(modelSetting(config.declaredOfficialModelsByProvider, providerId) || []),
  ]);
  return {
    officialModels: [],
    officialModelIds: catalog.officialModelIds,
    officialModelOrder: catalog.officialModelOrder,
    thirdPartyModels: selectedModels,
    thirdPartyModelMetadata: catalog.thirdPartyModelMetadata,
    manualThirdPartyModels:
      modelSetting(config.manualThirdPartyModelsByProvider, providerId) || [],
    upstreamModels: uniqueModelIds([
      ...(modelSetting(config.upstreamModelsByProvider, providerId) || []),
      ...selectedModels,
    ]),
    defaultModel: globalDefaultForProvider(config, selectedModels),
  };
}

function isDraftObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function draftValuesEqual(left: unknown, right: unknown): boolean {
  if (Object.is(left, right)) return true;
  if (Array.isArray(left) || Array.isArray(right)) {
    return Array.isArray(left) &&
      Array.isArray(right) &&
      left.length === right.length &&
      left.every((value, index) => draftValuesEqual(value, right[index]));
  }
  if (!isDraftObject(left) || !isDraftObject(right)) return false;
  const leftKeys = Object.keys(left);
  return leftKeys.length === Object.keys(right).length &&
    leftKeys.every((key) => (
      Object.prototype.hasOwnProperty.call(right, key) && draftValuesEqual(left[key], right[key])
    ));
}

// 比较草稿与已保存配置时忽略 settingsRevision 和对象键顺序。
function configsHaveSameDraftValues(left: Config | null, right: Config | null) {
  if (!left || !right) return left === right;
  const { settingsRevision: _leftRevision, ...leftValues } = left;
  const { settingsRevision: _rightRevision, ...rightValues } = right;
  return draftValuesEqual(leftValues, rightValues);
}

// 三方合并：提交之后被改动的字段保留草稿值，其余采用保存结果；数组按整体比较。
function mergeDraftValue(submitted: unknown, draft: unknown, saved: unknown): unknown {
  if (draftValuesEqual(submitted, draft)) return saved;
  if (!isDraftObject(submitted) || !isDraftObject(draft) || !isDraftObject(saved)) return draft;
  const merged: Record<string, unknown> = {};
  for (const key of new Set([...Object.keys(submitted), ...Object.keys(draft), ...Object.keys(saved)])) {
    const value = mergeDraftValue(submitted[key], draft[key], saved[key]);
    if (value !== undefined) merged[key] = value;
  }
  return merged;
}

function reconcileSavedDraft(submitted: Config, draft: Config | null, saved: Config) {
  const config = draft
    ? { ...mergeDraftValue(submitted, draft, saved) as Config, settingsRevision: saved.settingsRevision }
    : saved;
  return { config, dirty: !configsHaveSameDraftValues(config, saved) };
}

export function App({
  embedded = false,
  modalContainer,
  modalVisible = true,
  onAfterClose,
  onClose,
}: AppProps) {
  const [config, setConfig] = useState<Config | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const persistedConfigRef = useRef<Config | null>(null);
  // 最新草稿，供异步结果与函数式更新读取，不受渲染闭包滞后影响。
  const draftConfigRef = useRef<Config | null>(config);
  draftConfigRef.current = config;
  const loadGenerationRef = useRef(0);
  const overlayActive = !embedded || modalVisible;
  const activeRef = useRef(overlayActive);
  activeRef.current = overlayActive;
  // 渠道控制器在运行状态 hook 之后创建，经稳定事件转交。
  const handleStatusResponse = useStableEvent(
    (next: RuntimeStatus) => channelController.noteStatusNotice(next.channelNotice ?? null),
  );
  const { status, setStatus, refreshStatus, refreshStatusForLoad,
    restartStatusError, setRestartStatusError, acceptConfigApply, configApplyError, retryConfigApply } =
    useRuntimeStatus({
      active: overlayActive,
      embedded,
      onStatusResponse: handleStatusResponse,
    });
  const [pluginMarketplaceStatus, setPluginMarketplaceStatus] =
    useState<PluginMarketplaceStatus | null>(null);
  const [providerStatus, setProviderStatus] = useState<ProviderStatus | null>(
    null,
  );
  const [currentProviderSnapshot, setCurrentProviderSnapshot] =
    useState<CurrentProviderSnapshot | null>(null);
  const [channelList, setChannelList] = useState<ChannelList | null>(null);
  const [channelNotice, setChannelNotice] = useState<string | null>(null);
  const [channelLoadError, setChannelLoadError] = useState<string | null>(null);
  const [channelActionError, setChannelActionError] = useState<string | null>(null);
  const [channelVersionConflict, setChannelVersionConflict] = useState(false);
  const [restartAfterSwitchPending, setRestartAfterSwitchPending] = useState(false);
  const [officialAccountsRefreshKey, setOfficialAccountsRefreshKey] = useState(0);
  const [routerSessionDiagnosis, setRouterSessionDiagnosis] =
    useState<RouterSessionDiagnosis | null>(null);
  const [fastContextToolsStatus, setFastContextToolsStatus] =
    useState<FastContextToolsStatus>(UNKNOWN_FAST_CONTEXT_TOOLS_STATUS);
  const [dirty, setDirty] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);
  const saveInFlightRef = useRef(false);
  const [portalContainer, setPortalContainer] = useState<HTMLElement | null>(
    null,
  );
  const [systemSettingsOpen, setSystemSettingsOpen] = useState(false);
  const [navRequest, setNavRequest] = useState<{ page: SettingsPageId; seq: number } | null>(null);
  const handleOpenStorageCleanup = useCallback(() => {
    setSystemSettingsOpen(false);
    setNavRequest((prev) => ({ page: "storageCleanup", seq: (prev?.seq ?? 0) + 1 }));
  }, []);
  const [configRepairNotice, setConfigRepairNotice] = useState<{ tone: "info" | "success" | "error"; text: string } | null>(null);
  const popupContainer = modalContainer ?? null;
  const noticeController = useAppNoticeController();
  const confirmationController = useConfirmationController();
  const setNotice = noticeController.setNotice;
  const setConfirmation = confirmationController.setConfirmation;
  const latestConfigApplyRef = useRef(status.configApply);
  latestConfigApplyRef.current = status.configApply;
  // 配置应用失败统一由 ConfigApplyErrorToast 展示，这里只补充附加说明。
  const notifyConfigApply = useCallback((next: ConfigApplyStatus, extraText = "") => {
    if (next.state === "failed") {
      const note = extraText.replace(/^；/, "").trim();
      if (note) setNotice({ tone: "info", text: note });
      return;
    }
    const notice = configApplyNotice(next);
    setNotice(extraText ? { ...notice, text: `${notice.text}${extraText}` } : notice);
  }, [setNotice]);
  // 模型设置的提示由 useModelSelection 生成，与浮动失败提示相同的失败文案不再重复显示。
  const handleModelSelectionNotice = useCallback((nextNotice: SetStateAction<Notice>) => {
    const resolved = typeof nextNotice === "function"
      ? nextNotice(noticeController.getSnapshot())
      : nextNotice;
    const currentApply = latestConfigApplyRef.current;
    if (
      resolved.tone === "error" &&
      currentApply?.state === "failed" &&
      resolved.text === configApplyNotice(currentApply).text
    ) {
      return;
    }
    setNotice(resolved);
  }, [noticeController, setNotice]);
  const handleRetryConfigApply = useCallback(() => {
    void retryConfigApply();
  }, [retryConfigApply]);
  useEffect(() => {
    if (restartStatusError) setNotice({ tone: "error", text: restartStatusError });
  }, [restartStatusError, setNotice]);
  const previousConfigApplyRef = useRef(status.configApply);
  useEffect(() => {
    const notice = configApplyCompletionNotice(previousConfigApplyRef.current, status.configApply);
    previousConfigApplyRef.current = status.configApply;
    if (notice) setNotice(notice);
  }, [status.configApply, setNotice]);

  const provider = providerStatus?.provider;
  const isBusy = busy !== null;
  const setPersistedConfig = useCallback((next: Config) => {
    persistedConfigRef.current = next;
    draftConfigRef.current = next;
    setConfig(next);
  }, []);
  const editConfig = useCallback((next: Config) => {
    draftConfigRef.current = next;
    setConfig(next);
    setDirty(!configsHaveSameDraftValues(next, persistedConfigRef.current));
  }, []);
  const updateDraft = useCallback((update: (current: Config) => Config) => {
    const current = draftConfigRef.current;
    if (current) editConfig(update(current));
  }, [editConfig]);
  const setSubagentOptimization = useCallback((enabled: boolean) => {
    updateDraft((current) => ({ ...current, subagentOptimization: enabled }));
  }, [updateDraft]);
  const runOperation = useCallback(
    async (name: string, action: () => Promise<void>) => {
      if (isBusy) return;
      setBusy(name);
      try {
        await action();
      } catch (error) {
        setNotice({ tone: "error", text: errorText(error) });
      } finally {
        setBusy(null);
      }
    },
    [isBusy, setNotice],
  );
  const operationsStatus = useMemo(
    () => ({
      running: status.running,
      clientPlatform: status.clientPlatform,
      restartRequired: status.restartRequired,
      restartInProgress: status.restartInProgress,
      maintenance: status.maintenance,
      injectionScripts: status.injectionScripts,
      fastContextToolsActive: status.fastContextToolsActive,
      subagentOptimizationActive: status.subagentOptimizationActive,
      notificationChannelsActive: status.notificationChannelsActive,
      activeNotificationChannelCount: status.activeNotificationChannelCount,
    }),
    [
      status.running,
      status.clientPlatform,
      status.restartRequired,
      status.restartInProgress,
      status.maintenance,
      status.injectionScripts,
      status.fastContextToolsActive,
      status.subagentOptimizationActive,
      status.notificationChannelsActive,
      status.activeNotificationChannelCount,
    ],
  );
  const handleConfigResult = useStableEvent(
    (result: ConfigCommandResult) => applyCommandResult(result),
  );
  const {
    subagentModelOptions,
    modelState,
    modelEditorState,
    setModelState,
    modelPickerVisible,
    setModelPickerVisible,
    customModelInput,
    modelInputError,
    modelSyncWarning,
    draftAutoReviewSupported,
    setDraftAutoReviewSupported,
    draftModelSet,
    draft1MModelSet,
    draftModelContexts,
    updateDraftModelContext,
    toggleDraft1MModel,
    draftManualThirdPartyModelKeys,
    thirdPartyModelOptions,
    openModelPicker,
    toggleDraftModel,
    deleteDraftThirdPartyModel,
    updateCustomModelInput,
    addCustomModel,
    saveModelSelection,
    draftModelOrderMode,
    moveDraftModel,
    restoreDraftModelOrder,
    saveModelOrder,
  } = useModelSelection({
    config,
    currentProviderSnapshot,
    officialAccountAvailable: status.officialAccountAvailable === true,
    runOperation,
    applyConfigResult: handleConfigResult,
    setNotice: handleModelSelectionNotice,
  });

  const adoptChannelConfig = useStableEvent(
    (next: Config, restartRequired: boolean) => applyCommandResult({ config: next, restartRequired }),
  );
  const codexRunning = useStableEvent(() => status.running);
  const channelController = useMemo(
    () => createChannelController({
      call: invoke,
      readConfig: () => persistedConfigRef.current,
      adopt: adoptChannelConfig,
      setChannelList,
      setChannelNotice,
      codexRunning,
      confirmSwitch: (target) => confirmThroughDialog(confirmationController, SWITCH_CONFIRMATIONS[target]),
      restart: () => setRestartAfterSwitchPending(true),
    }),
    [adoptChannelConfig, codexRunning, confirmationController],
  );

  useEffect(() => {
    void load();
    return () => {
      loadGenerationRef.current += 1;
    };
  }, []);

  // 切换前已确认重启：等切换操作结束、界面用上最新状态后，直接执行既有的重启操作。
  useEffect(() => {
    if (!restartAfterSwitchPending || isBusy) return;
    setRestartAfterSwitchPending(false);
    void restartCodex();
  }, [restartAfterSwitchPending, isBusy]);

  async function load() {
    const generation = ++loadGenerationRef.current;
    const current = () => generation === loadGenerationRef.current;
    setLoadFailed(false);
    const timer = window.setTimeout(() => {
      if (!current()) return;
      setLoadFailed(true);
      setNotice({ tone: "error", text: "加载配置超时，请重新检查" });
    }, CONFIG_LOAD_TIMEOUT_MS);
    try {
      const result = await invoke<{
        config: Config;
        modelState?: ModelState;
        startupError?: string;
        officialAccountAvailable?: boolean;
        providerStatus?: ProviderStatus;
        currentProviderSnapshot?: CurrentProviderSnapshot | null;
        fastContextToolsStatus?: FastContextToolsStatus;
      }>("load_codey_config");
      window.clearTimeout(timer);
      if (!current()) return;
      setLoadFailed(false);
      setPersistedConfig(result.config);
      setProviderStatus(result.providerStatus ?? null);
      setCurrentProviderSnapshot(result.currentProviderSnapshot ?? null);
      if (typeof result.officialAccountAvailable === "boolean") {
        setStatus((currentStatus) => ({
          ...currentStatus,
          officialAccountAvailable: result.officialAccountAvailable,
        }));
      }
      setFastContextToolsStatus(
        result.fastContextToolsStatus ?? UNKNOWN_FAST_CONTEXT_TOOLS_STATUS,
      );
      if (result.modelState) setModelState(result.modelState);
      if (!activeRef.current) {
        // 控制台未显示时不探测运行状态，也不提示运行状态相关的结论；其余数据照常读取。
        await Promise.all([
          refreshPluginMarketplaceStatus(),
          refreshRouterSessionDiagnosis(),
          refreshChannels(),
        ]);
        if (!current()) return;
        if (result.startupError) {
          setNotice({ tone: "error", text: `自动启动失败：${result.startupError}` });
        }
        return;
      }
      const [next, , diagnosis] = await Promise.all([
        refreshStatusForLoad(),
        refreshPluginMarketplaceStatus(),
        refreshRouterSessionDiagnosis(),
        refreshChannels(),
      ]);
      if (!current()) return;
      const lastMigration = diagnosis?.lastMigration;
      const startupError = next.startupError || result.startupError;
      if (startupError) {
        setNotice({ tone: "error", text: `自动启动失败：${startupError}` });
      } else if (lastMigration?.message) {
        setNotice({
          tone: lastMigration.status === "migrated" ? "success" : "error",
          text: lastMigration.message,
        });
      } else if (next.restartRequired) {
        setNotice({ tone: "info", text: "已保存的配置需重启 Codex 后生效" });
      } else if (!next.running) {
        setNotice({ tone: "info", text: "Codey 运行时已就绪" });
      }
    } catch (error) {
      window.clearTimeout(timer);
      if (!current()) return;
      setLoadFailed(true);
      setNotice({ tone: "error", text: errorText(error) });
    }
  }

  function reportChannelOutcome(outcome: ChannelOutcome) {
    if (outcome.kind === "stale" || outcome.kind === "cancelled") return false;
    if (outcome.kind === "failed") {
      setChannelActionError(outcome.message);
      setChannelVersionConflict(outcome.conflict);
      setNotice({ tone: "error", text: outcome.message });
      return false;
    }
    setChannelActionError(null);
    setChannelVersionConflict(false);
    return true;
  }

  async function refreshChannels() {
    const outcome = await channelController.refresh();
    if (outcome.kind === "failed") {
      setChannelLoadError(outcome.message);
    } else if (outcome.kind === "applied") {
      setChannelLoadError(null);
      setChannelActionError(null);
      setChannelVersionConflict(false);
    }
  }

  // 渠道变更后当前 provider 随之变化，重新读取一次以免页面显示旧 provider；失败由调用方提示。
  async function refreshProviderAfterChannelChange() {
    const result = await invoke<
      ConfigCommandResult & { currentProviderSnapshot?: CurrentProviderSnapshot | null }
    >("load_codey_config");
    if (!applyRouteResult(result)) return;
    if (result.currentProviderSnapshot === undefined) setCurrentProviderSnapshot(null);
    await refreshStatus().catch(() => undefined);
  }

  async function switchChannel(channelId: string | null, defaultModel?: string) {
    if (dirty || isBusy) return;
    await runOperation("switch-channel", async () => {
      const outcome = await channelController.select(channelId, defaultModel);
      if (!reportChannelOutcome(outcome)) return;
      setOfficialAccountsRefreshKey((key) => key + 1);
      setNotice(await noticeAfterChannelChange(refreshProviderAfterChannelChange, {
        tone: "info",
        text: outcome.kind === "applied" && outcome.restart === "next-start"
          ? "已切换渠道，下次启动 Codex 时生效"
          : "已切换渠道",
      }));
    });
  }

  // 切换官方账号即切换渠道：在操作锁内执行，未保存的修改存在时不切换。
  async function switchOfficialAccount(accountId: string): Promise<OfficialAccountsResult | null> {
    if (dirty || isBusy) return null;
    let accounts: OfficialAccountsResult | null = null;
    await runOperation("switch-official-account", async () => {
      const switched = await channelController.switchOfficialAccount(accountId);
      accounts = switched.accounts;
      if (switched.listError) setChannelLoadError(switched.listError);
      if (!reportChannelOutcome(switched.outcome)) return;
      setNotice(await noticeAfterChannelChange(refreshProviderAfterChannelChange, {
        tone: "info",
        text: switched.outcome.kind === "applied" && switched.outcome.restart === "next-start"
          ? "已切换官方账号，下次启动 Codex 时生效"
          : "已切换官方账号",
      }));
    });
    return accounts;
  }

  async function saveChannelDefaultModel(channelId: string, model: string) {
    if (dirty || isBusy) return;
    await runOperation("save-channel-default-model", async () => {
      const outcome = await channelController.setDefaultModel(channelId, model);
      if (!reportChannelOutcome(outcome)) return;
      setNotice(await noticeAfterChannelChange(
        refreshProviderAfterChannelChange,
        outcome.kind === "applied" && outcome.restartRequired
          ? { tone: "info", text: "已保存渠道默认模型，重启 Codex 后生效" }
          : { tone: "success", text: "已保存渠道默认模型" },
      ));
    });
  }

  async function refreshRouterSessionDiagnosis() {
    try {
      const next = await invoke<RouterSessionDiagnosis>(
        "codey_router_session_diagnosis",
      );
      setRouterSessionDiagnosis(next);
      return next;
    } catch (error) {
      const next: RouterSessionDiagnosis = {
        affectedSessionCount: 0,
        targetProviders: [],
        lastMigration: {
          status: "failed",
          message: `诊断历史会话失败：${errorText(error)}`,
        },
      };
      setRouterSessionDiagnosis(next);
      return next;
    }
  }

  async function refreshPluginMarketplaceStatus() {
    try {
      const next = await invoke<PluginMarketplaceStatus>(
        "plugin_marketplace_status",
      );
      setPluginMarketplaceStatus(next);
      return next;
    } catch (error) {
      const next: PluginMarketplaceStatus = {
        status: "error",
        needsRepair: true,
        message: errorText(error),
      };
      setPluginMarketplaceStatus(next);
      return next;
    }
  }

  // submittedDraft 是发起保存时的草稿；保存期间新增的修改按它为基准保留。
  async function persist(next: Config, submittedDraft: Config | null = config) {
    const result = await invoke<{
      config: Config;
      providerStatus?: ProviderStatus;
      currentProviderSnapshot?: CurrentProviderSnapshot | null;
      modelState?: ModelState;
      configApply?: ConfigApplyStatus | null;
      restartRequired?: boolean;
      modelHotReloaded?: boolean;
      modelHotReloadError?: string;
      subagentConfigHotReloaded?: boolean;
      subagentConfigRepaired?: boolean;
      subagentConfigHealth?: string;
      subagentConfigRepairReasons?: string[];
      subagentConfigHotReloadError?: string;
      fastContextToolsStatus?: FastContextToolsStatus;
    }>("save_codey_config", { config: next });
    if (!applyCommandResult(result, (incoming) => adoptCommandConfig(incoming, submittedDraft))) return null;
    setFastContextToolsStatus(
      result.fastContextToolsStatus ?? UNKNOWN_FAST_CONTEXT_TOOLS_STATUS,
    );
    window.dispatchEvent(
      new CustomEvent("codey:config-changed", {
        detail: {
          config: result.config,
          currentProviderSnapshot: result.currentProviderSnapshot,
        },
      }),
    );
    await refreshStatus().catch(() => undefined);
    // 后台应用可能在刷新期间完成，提示以最新的应用状态为准。
    if (result.configApply) result.configApply = acceptConfigApply(result.configApply);
    return result;
  }

  async function persistNotificationChannels(
    current: Config,
    channels: NotificationChannel[],
    successText: string,
  ) {
    if (isBusy) return false;
    setBusy("save-notification-channel");
    try {
      const result = await persist({
        ...current,
        webhook: {
          ...current.webhook,
          channels,
        },
      });
      if (result) {
        if (result.configApply) {
          notifyConfigApply(result.configApply);
        } else {
          setNotice({ tone: "success", text: successText });
        }
      }
      return true;
    } catch (error) {
      setNotice({ tone: "error", text: errorText(error) });
      return false;
    } finally {
      setBusy(null);
    }
  }

  async function addNotificationChannel(channel: NotificationChannel) {
    if (!config) return false;
    const channels = config.webhook.channels.some(
      (existing) => existing.id === channel.id,
    )
      ? config.webhook.channels
      : [...config.webhook.channels, channel];
    return persistNotificationChannels(
      config,
      channels,
      "通知渠道已保存，自动通知已生效",
    );
  }

  async function updateNotificationChannel(
    channelId: string,
    patch: Partial<NotificationChannel>,
  ) {
    if (!config) return false;
    const channels = config.webhook.channels.map((channel) =>
      channel.id === channelId ? { ...channel, ...patch } : channel,
    );
    return persistNotificationChannels(
      config,
      channels,
      "通知渠道已更新，自动通知已生效",
    );
  }

  async function removeNotificationChannel(channelId: string) {
    if (!config) return false;
    const channels = config.webhook.channels.filter(
      (channel) => channel.id !== channelId,
    );
    return persistNotificationChannels(
      config,
      channels,
      "通知渠道已删除",
    );
  }

  async function syncCurrentProvider() {
    if (dirty || isBusy) return;
    await runOperation("sync-provider", async () => {
      const result = await invoke<{
        config: Config;
        providerStatus: ProviderStatus;
        currentProviderSnapshot?: CurrentProviderSnapshot | null;
        modelState: ModelState;
        configApply?: ConfigApplyStatus | null;
        restartRequired?: boolean;
      }>("sync_current_provider");
      if (!applyCommandResult(result)) return;
      if (result.currentProviderSnapshot === undefined) setCurrentProviderSnapshot(null);
      void refreshChannels();
      setNotice({
        tone: result.restartRequired ? "info" : "success",
        text: result.restartRequired
          ? "已重新读取 Codex 配置，重启后应用当前 provider"
          : "已重新读取 Codex 配置",
      });
      window.dispatchEvent(
        new CustomEvent("codey:config-changed", {
          detail: {
            config: result.config,
            currentProviderSnapshot: result.currentProviderSnapshot,
          },
        }),
      );
    });
  }

  function adoptCommandConfig(incoming: Config, submittedDraft: Config | null = null) {
    if (isStaleConfig(persistedConfigRef.current, incoming)) return null;
    if (!submittedDraft) {
      setPersistedConfig(incoming);
      return { dirty: false };
    }
    const merged = reconcileSavedDraft(submittedDraft, draftConfigRef.current, incoming);
    persistedConfigRef.current = incoming;
    draftConfigRef.current = merged.config;
    setConfig(merged.config);
    return merged;
  }

  function applyCommandResult(
    result: ConfigCommandResult & { currentProviderSnapshot?: CurrentProviderSnapshot | null },
    adoptConfig: (incoming: Config) => { dirty: boolean } | null = adoptCommandConfig,
  ) {
    if (!applyConfigCommandResult(result, {
      adoptConfig, acceptConfigApply, setDirty, setProviderStatus, setModelState, setStatus,
    })) return false;
    if (result.currentProviderSnapshot !== undefined) {
      setCurrentProviderSnapshot(result.currentProviderSnapshot);
    }
    return true;
  }

  function applyRouteResult(
    result: ConfigCommandResult & { currentProviderSnapshot?: CurrentProviderSnapshot | null },
  ) {
    if (!applyCommandResult(result)) return false;
    window.dispatchEvent(
      new CustomEvent("codey:config-changed", {
        detail: {
          config: result.config,
          currentProviderSnapshot: result.currentProviderSnapshot,
        },
      }),
    );
    return true;
  }

  async function fetchRouteModels() {
    if (!config) return;
    if (currentProviderSnapshot?.usesOfficialAccountAuth) {
      await syncCurrentProvider();
      return;
    }
    await runOperation("fetch-route-models", async () => {
      const savedConfig = config;
      try {
        const result = await invoke<{
          config: Config;
          providerStatus: ProviderStatus;
          modelState: ModelState;
          routeModelState: ModelState;
          models: string[];
          configApply?: ConfigApplyStatus | null;
          restartRequired?: boolean;
          modelHotReloaded?: boolean;
        }>("fetch_route_models", {
          expectedRevision: savedConfig.settingsRevision,
        });
        if (!applyRouteResult(result)) return;
        openModelPicker(
          { ...result.routeModelState, officialModels: [] },
          "",
          currentProviderSnapshot?.id || null,
        );
        setNotice({
          tone: "success",
          text: `已同步当前 provider 的 ${result.models.length} 个模型，请勾选要启用的模型`,
        });
      } catch (error) {
        const warning = `自动同步失败：${errorText(error)}。仍可手动录入当前 provider 支持的模型 ID。`;
        const fallbackState = currentProviderSnapshot
          ? currentProviderModelState(
            savedConfig,
            modelState,
            currentProviderSnapshot,
          )
          : modelState;
        openModelPicker(
          fallbackState,
          warning,
          currentProviderSnapshot?.id || null,
        );
        setNotice({
          tone: "error",
          text: "模型同步失败，已打开手动配置",
        });
      }
    });
  }

  async function saveOfficialRouteSettings(
    models: string[],
    showAccountUsageInHeader: boolean,
    knownOfficialModels: string[],
    modelContexts: Record<string, ModelContextConfig>,
  ) {
    if (!config) return false;
    if (!currentProviderSnapshot?.usesOfficialAccountAuth) return false;
    if (models.length === 0) {
      setNotice({ tone: "info", text: "官方账号至少需要保留一个模型" });
      return false;
    }
    let saved = false;
    await runOperation("save-official-route-settings", async () => {
      const modelResult = await invoke<{
        config: Config;
        modelState: ModelState;
        configApply?: ConfigApplyStatus | null;
        restartRequired?: boolean;
        modelHotReloaded?: boolean;
      }>("save_official_route_models", {
        routeId: currentProviderSnapshot.id,
        models,
        knownOfficialModels,
        supports1MContextModels: [],
        enabled: true,
        showAccountUsageInHeader,
        modelContexts,
      });
      if (!applyRouteResult(modelResult)) return;
      saved = true;
      if (modelResult.configApply) {
        notifyConfigApply(modelResult.configApply);
        return;
      }
      setNotice({
        tone: modelResult.restartRequired ? "info" : "success",
        text: modelResult.restartRequired
          ? "官方账号设置已保存，重启 Codex 后完全生效"
          : "官方账号设置已保存，模型与额度展示已更新",
      });
    });
    return saved;
  }

  async function setRouteDefaultModel(model: string) {
    if (!config) return;
    const providerId = currentProviderSnapshot?.ownershipKey;
    if (!providerId) {
      setNotice({ tone: "error", text: `模型 ${model} 不属于当前 provider` });
      return;
    }
    const configuredOfficialModels = modelSetting(config.selectedModelsByProvider, providerId) || [];
    const enabledModels = currentProviderSnapshot.usesOfficialAccountAuth
      ? configuredOfficialModels.length > 0
        ? configuredOfficialModels
        : modelState.officialModelIds
      : [
          ...(modelSetting(config.selectedModelsByProvider, providerId) || []),
          ...(modelSetting(config.declaredOfficialModelsByProvider, providerId) || []),
        ];
    if (!enabledModels.some((candidate) => modelIdsEqual(candidate, model))) {
      setNotice({ tone: "error", text: `模型 ${model} 不属于当前 provider` });
      return;
    }
    await runOperation("save-default-model", async () => {
      const result = await invoke<{
        config: Config;
        modelState: ModelState;
        configApply?: ConfigApplyStatus | null;
        restartRequired?: boolean;
      }>("save_default_model", { model });
      if (!applyRouteResult(result)) return;
      // 已选渠道时该命令写入渠道默认模型，渠道列表随之刷新。
      void refreshChannels();
      if (result.configApply) {
        notifyConfigApply(result.configApply);
        return;
      }
      const channelId = result.config.selectedChannelId;
      const scope = channelId && currentProviderSnapshot.channelId === channelId ? "当前渠道" : "全局";
      setNotice({
        tone: result.restartRequired ? "info" : "success",
        text: `已将${scope}默认模型设为「${currentProviderSnapshot.id} / ${model}」`,
      });
    });
  }

  async function saveCurrent() {
    if (!config || !dirty || saveInFlightRef.current) return;
    saveInFlightRef.current = true;
    const submitted = config;
    try {
      await runOperation("save", async () => {
        const result = await persist(submitted);
        if (!result) return;
        if (result.configApply) {
          notifyConfigApply(result.configApply);
          return;
        }
        const subagentHotReloaded = Boolean(result.subagentConfigHotReloaded);
        const subagentHotReloadFailed = Boolean(result.subagentConfigHotReloadError);
        const subagentConfigRepaired = Boolean(result.subagentConfigRepaired);
        setNotice({
          tone:
            result.restartRequired || subagentHotReloadFailed
              ? "info"
              : "success",
          text: subagentConfigRepaired
            ? "Codey 设置已保存；已校验并修复子代理运行配置，下一次派生将使用当前角色映射"
            : subagentHotReloaded
              ? "Codey 设置已保存；子代理模型和思考强度已实时更新"
            : subagentHotReloadFailed
              ? "Codey 设置已保存；子代理配置暂未能热更新，重启 Codex 后生效"
              : result.restartRequired
                ? "Codey 设置已保存，启动参数将在重启 Codex 后生效"
                : "Codey 设置已保存",
        });
      });
    } finally {
      saveInFlightRef.current = false;
    }
  }

  // 恢复上次保存的设置；close 为 false 时控制台保持打开。
  function discardSettings(close = true) {
    if (isBusy) return;
    if (persistedConfigRef.current) {
      draftConfigRef.current = persistedConfigRef.current;
      setConfig(persistedConfigRef.current);
    }
    setDirty(false);
    setModelPickerVisible(false);
    confirmationController.clear();
    if (close) onClose?.();
  }

  function askDiscardChanges() {
    if (isBusy || !dirty) return;
    setConfirmation({
      action: "discard-settings",
      title: "放弃未保存的更改？",
      description: "将恢复上次保存的设置，控制台保持打开。",
      confirmLabel: "放弃更改",
      run: () => discardSettings(false),
    });
  }

  function closeSettings() {
    if (isBusy) return;
    if (!dirty) { discardSettings(); return; }
    setConfirmation({
      action: "discard-settings",
      title: "放弃未保存的设置？",
      description: "关闭后将恢复上次保存的设置。",
      confirmLabel: "放弃更改并关闭",
      run: () => discardSettings(),
    });
  }

  function askRestartCodex(
    description = "当前 Codex 客户端将被关闭并由 Codey 自动重新拉起，正在执行的本地任务会被中断。",
  ) {
    if (restartStatusError) {
      void runOperation("restart", async () => {
        const next = await refreshStatus();
        setNotice({
          tone: next.startupError ? "error" : "info",
          text: next.startupError || (next.restartInProgress
            ? "Codex 仍在重启，请稍候"
            : next.running ? "Codex 已运行" : "Codex 未运行"),
        });
      });
      return;
    }
    setConfirmation({
      action: "restart",
      title: "重启 Codex？",
      description,
      confirmLabel: "重启 Codex",
      run: () => void restartCodex(),
    });
  }

  function askRepairCodexConfig() {
    if (isBusy) return;
    setConfirmation({
      action: "repair-codex-config",
      title: "修复 Codex 配置？",
      description: "将检查配置文件及相关路径，修改已有配置前自动备份，并修复能够确认的问题。修复成功后，请从 Codey 重启 Codex 使修改生效。",
      confirmLabel: "确认修复",
      run: () => void repairCodexConfig(),
    });
  }

  async function repairCodexConfig() {
    await runOperation("repair-codex-config", async () => {
      const report = (notice: { tone: "info" | "success" | "error"; text: string }) => {
        setConfigRepairNotice(notice);
        setNotice(notice);
      };
      report({ tone: "info", text: "正在检查并修复 Codex 配置…" });
      try {
        const result = await invoke<{
          message: string;
          configPath: string;
          repaired: boolean;
          backupPath?: string | null;
        }>("repair_codex_config");
        const summary = result.message || (result.repaired
          ? "Codex 配置已修复"
          : "Codex 配置检查通过，无需修改");
        const restartHint = "修复成功，请从 Codey 重启 Codex 使修改生效。";
        const backupPath = result.backupPath ? String(result.backupPath) : null;
        // 后端消息已含重启提示或备份位置时不再重复追加
        report({
          tone: "success",
          text: [
            result.repaired && !summary.includes("重启 Codex") ? restartHint : null,
            summary,
            `配置文件：${result.configPath}`,
            backupPath && !summary.includes(backupPath) ? `备份文件：${backupPath}` : null,
          ].filter(Boolean).join("\n"),
        });
      } catch (error) {
        report({ tone: "error", text: `Codex 配置修复未完成：${errorText(error)}。请查看 Codey 错误日志；连接中断时可重新检查执行结果。` });
      }
    });
  }

  function askMigrateRouterSessions(targetProvider: string) {
    const count = routerSessionDiagnosis?.affectedSessionCount ?? 0;
    setConfirmation({
      action: "migrate-codey-router-sessions",
      title: "改写历史会话归属？",
      description: `将把 ${count} 个仍标记为内置路由的历史会话改写为「${targetProvider}」。改写前会备份；进行中会暂时关闭并重新打开 Codex，正在执行的本地任务会被中断。`,
      confirmLabel: "确认迁移",
      run: () => void migrateRouterSessions(targetProvider),
    });
  }

  async function migrateRouterSessions(targetProvider: string) {
    await runOperation("migrate-router-sessions", async () => {
      const result = await invoke<{ status?: string }>(
        "migrate_codey_router_sessions",
        { targetProvider },
      );
      setNotice({
        tone: "info",
        text:
          result.status === "already_restarting"
            ? "已有重启或迁移正在进行，请稍后再试。"
            : "正在改写历史会话归属，Codex 会暂时关闭并重新打开。",
      });
    });
  }

  function askRemoveNotificationChannel(channel: NotificationChannel) {
    const channelName = getNotificationChannelDefinition(channel.kind).addLabel;
    setConfirmation({
      action: "delete-notification-channel",
      title: `删除${channelName}通知渠道？`,
      description:
        "将立即移除这个通知渠道，删除后不会再接收自动通知。",
      confirmLabel: "删除渠道",
      run: () => void removeNotificationChannel(channel.id),
    });
  }

  async function restartCodex() {
    if (!config) return;
    await runOperation("restart", async () => {
      if (dirty) await persist(config);
      setNotice({
        tone: "info",
        text: "正在重启 Codex，Codey 将自动重新拉起客户端…",
      });
      try {
        await withTimeout(invoke("restart_codey"), 10_000,
          "重启请求超时，暂时无法确认执行状态，请点击重新查询状态");
      } catch (error) {
        setRestartStatusError("暂时无法确认重启请求的执行状态，请点击重新查询状态");
        throw error;
      }
      setStatus((current) => ({
        ...current,
        restartInProgress: true,
      }));
    });
  }

  async function repairPluginMarketplace() {
    await runOperation("repair-plugin-marketplace", async () => {
      const result = await withTimeout(
        invoke<PluginMarketplaceStatus>("repair_plugin_marketplace"),
        30_000,
        "插件市场修复超时，请稍后重试",
      );
      setPluginMarketplaceStatus(result);
      if (result.status === "ready") {
        setNotice({
          tone: "success",
          text:
            result.configChanged || result.initializedRemote
              ? "插件市场已修复并立即生效，无需重启 Codex"
              : "插件市场状态正常，无需修改",
        });
        return;
      }
      setNotice({
        tone: "error",
        text: "插件市场仍有缺失项，请检查本地市场文件后重试",
      });
    });
  }

  const handleCloseSettings = useStableEvent(closeSettings);
  const handleDiscardChanges = useStableEvent(askDiscardChanges);
  const handleSaveCurrent = useStableEvent(() => void saveCurrent());
  // 只响应设置页内的快捷键；弹窗挂在设置页之外，各自管理保存动作。
  const handleSaveShortcut = useStableEvent((event: ReactKeyboardEvent<HTMLElement>) => {
    if (event.key.toLowerCase() !== "s" || !(event.metaKey || event.ctrlKey) || event.shiftKey || event.altKey) return;
    if (!dirty || !(event.target as Element).closest?.(".settings-layout")) return;
    event.preventDefault();
    if (!isBusy) void saveCurrent();
  });
  const handleRepairPluginMarketplace = useStableEvent(
    () => void repairPluginMarketplace(),
  );
  const handleRestartCodex = useStableEvent(() => askRestartCodex());
  const handleConfigChange = useStableEvent(editConfig);
  const handleAddNotificationChannel = useStableEvent(addNotificationChannel);
  const handleNotificationChannelChange = useStableEvent(
    updateNotificationChannel,
  );
  const handleRequestRemoveNotificationChannel = useStableEvent(
    askRemoveNotificationChannel,
  );
  const handleSubagentOptimizationChange = useStableEvent(
    (checked: boolean) => setSubagentOptimization(checked),
  );
  const handleSyncCurrentProvider = useStableEvent(
    () => void syncCurrentProvider(),
  );
  const handleFetchRouteModels = useStableEvent(() => {
    void fetchRouteModels();
  });
  const handleToggleAccountUsage = useStableEvent((checked: boolean) => {
    if (!config) return;
    editConfig({
      ...config,
      showAccountUsageInHeader: checked,
    });
  });
  const handleCacheValidMinutesChange = useStableEvent((minutes: number) => {
    if (!config) return;
    editConfig({
      ...config,
      cacheValidMinutes: minutes,
    });
  });
  const handleSaveOfficialRouteSettings = useStableEvent(
    saveOfficialRouteSettings,
  );
  const handleSetRouteDefaultModel = useStableEvent((model: string) => {
    void setRouteDefaultModel(model);
  });
  const handleSelectChannel = useStableEvent(
    (channelId: string | null, defaultModel?: string) => void switchChannel(channelId, defaultModel),
  );
  const handleSetChannelDefaultModel = useStableEvent(
    (channelId: string, model: string) => void saveChannelDefaultModel(channelId, model),
  );
  const handleSwitchOfficialAccount = useStableEvent(switchOfficialAccount);
  const handleOfficialAccountsChanged = useStableEvent(() => void refreshChannels());
  const handleRefreshChannels = useStableEvent(
    () => void runOperation("reload-config", load),
  );
  const handleModelPickerOpenChange = useStableEvent((open: boolean) => {
    if (!isBusy || open) setModelPickerVisible(open);
  });
  if (!config || !provider) {
    const loadingContent = (
      <main className={`app-shell loading-shell${loadFailed ? " is-error" : ""}`}>
        <div className="loading-card">
          <div className="loading-mark">
            <GitBranch size={18} />
          </div>
          <div className="loading-body">
            <strong>{loadFailed ? "Codey 加载失败" : "正在载入 Codey"}</strong>
            <p>
              <NoticeLoadingText controller={noticeController} />
            </p>
            {loadFailed && (
              <div className="mt-3.5">
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={isBusy}
                  onPress={() => void runOperation("reload-config", load)}
                >
                  重新检查
                </Button>
              </div>
            )}
          </div>
          {!loadFailed && (
            <LoaderCircle
              className="animate-spin loading-animate-spin"
              size={18}
              aria-hidden="true"
            />
          )}
        </div>
      </main>
    );
    return embedded ? (
      <SettingsModalShell
        afterClose={onAfterClose}
        container={modalContainer}
        onCancel={handleCloseSettings}
        title="Codey 配置"
        visible={modalVisible}
      >
        {loadingContent}
      </SettingsModalShell>
    ) : (
      loadingContent
    );
  }

  // 已保存的配置需重启生效时，重启按钮提示等待重启。
  const waitingForRestart = !restartStatusError && status.running
    && !status.restartInProgress && busy !== "restart" && status.restartRequired === true;

  const saving = busy === "save";
  const isMacClient = status.clientPlatform === "macos";
  const saveBar = (dirty || saving) && (
    <div className="settings-save-bar" role="region" aria-label="未保存的更改">
      <span className="settings-save-bar-text" role="status">
        <span aria-hidden="true" />
        有未保存的更改
      </span>
      <Button disabled={isBusy} onPress={handleDiscardChanges} size="sm" variant="ghost">
        放弃
      </Button>
      <Button
        aria-keyshortcuts={isMacClient ? "Meta+S" : "Control+S"}
        aria-label={saving ? "正在保存设置" : "保存更改"}
        disabled={isBusy}
        loading={saving}
        onPress={handleSaveCurrent}
        size="sm"
      >
        {!saving && <Save size={14} aria-hidden="true" />}
        <span>{saving ? "保存中" : "保存更改"}</span>
        {!saving && <kbd className="settings-save-bar-kbd" aria-hidden="true">{isMacClient ? "⌘S" : "Ctrl+S"}</kbd>}
      </Button>
    </div>
  );
  const pinnedAnnouncement = pinnedAnnouncementFor(status.codexAppVersion);

  const brand = (
    <div className="sidebar-brand">
      <CodeyBrandMark />
      <div className="sidebar-brand-text">
        <h1>Codey</h1>
        <span>控制台</span>
      </div>
    </div>
  );

  const codexStatusTone = restartStatusError
    ? "warning"
    : status.restartInProgress
      ? "pending"
      : status.running
        ? "running"
        : "stopped";

  const sidebarFooter = (
    <>
      {embedded && (
        <div className={`codex-status-card is-${codexStatusTone}`}>
          <span className="codex-status-dot" aria-hidden="true" />
          <div className="codex-status-text">
            <strong>Codex</strong>
            <span>{restartStatusError ? "状态未知" : status.restartInProgress ? "正在重启" : status.running ? "运行中" : "未运行"}</span>
          </div>
          <Button
            aria-label={restartStatusError ? "重新查询状态" : waitingForRestart ? "等待重启 Codex，点击重启以应用配置" : status.running ? "重启 Codex" : "Codex 未运行"}
            className={`codex-status-action${waitingForRestart ? " is-warning" : ""}`}
            disabled={isBusy || (!restartStatusError && (status.restartInProgress || !status.running))}
            onPress={handleRestartCodex}
            size="sm"
            variant="ghost"
          >
            {busy === "restart" || (status.restartInProgress && !restartStatusError) ? (
              <LoaderCircle className="animate-spin" size={13} aria-hidden="true" />
            ) : (
              <RefreshCw size={13} aria-hidden="true" />
            )}
            <span>{restartStatusError ? "重新查询" : waitingForRestart ? "等待重启" : "重启"}</span>
          </Button>
        </div>
      )}
      <div className="sidebar-footer-bar">
        <div className="sidebar-footer-left">
          <span className="sidebar-footer-version font-mono">
            v{status.appVersion || "0.2.0"}
          </span>
        </div>
        <div className="sidebar-footer-right">
          {embedded && (
            <Button
              aria-label="打开 Codey GitHub 仓库"
              className="sidebar-footer-icon-btn"
              onPress={() => window.open("https://github.com/IpiggyI/codey", "_blank", "noopener,noreferrer")}
              size="icon-sm"
              title="GitHub 仓库"
              variant="ghost"
            >
              <IconBrandGithub size={15} aria-hidden="true" />
            </Button>
          )}
          <Button
            aria-label="系统设置与偏好"
            className="sidebar-footer-icon-btn"
            onPress={() => setSystemSettingsOpen(true)}
            size="icon-sm"
            title="系统设置与偏好"
            variant="ghost"
          >
            <IconSettings size={15} aria-hidden="true" />
          </Button>
        </div>
      </div>
    </>
  );

  const appContent = (
    <main
      className={`app-shell${embedded ? " embedded" : ""}`}
      onKeyDown={handleSaveShortcut}
      ref={setPortalContainer}
    >
      <a
        className="skip-link"
        href="#codey-settings-content"
        onClick={(event) => {
          // 页内锚点无法跨越 ShadowRoot，直接在当前控制台内移动焦点。
          const target = event.currentTarget
            .closest(".app-shell")
            ?.querySelector<HTMLElement>("#codey-settings-content");
          if (!target) return;
          event.preventDefault();
          target.focus();
        }}
      >
        跳至设置内容
      </a>

      {embedded && (
        <Button
          aria-label="关闭配置"
          className="settings-close-button"
          disabled={isBusy}
          onPress={handleCloseSettings}
          size="icon"
          variant="ghost"
        >
          <X size={16} aria-hidden="true" />
        </Button>
      )}

      <SettingsLayout
        active={overlayActive}
        brand={brand}
        contentHeader={
          <PinnedAnnouncementBanner announcement={pinnedAnnouncement} launchId={status.codeyLaunchId} />
        }
        contentFooter={saveBar}
        sidebarFooter={sidebarFooter}
        navigationRequest={navRequest}
        sections={{
          overview: (active) => (
            <>
              <OperationsPanel
                active={active}
                fastContextToolsStatus={fastContextToolsStatus}
                status={operationsStatus}
                busy={busy}
                isBusy={isBusy}
                pluginMarketplaceStatus={pluginMarketplaceStatus}
                onRepairPluginMarketplace={handleRepairPluginMarketplace}
                onRestart={handleRestartCodex}
                restartStatusUnknown={Boolean(restartStatusError)}
                showRestartAction={!embedded}
              />

              {/* 基础功能页配置区：各区块按上游的描边容器分组排布 */}
              <div className="overview-config">
                {/* Codex 功能策略（含启动代理） */}
                <FeaturePolicyCard
                  config={config}
                  fastContextToolsStatus={fastContextToolsStatus}
                  isWindowsClient={status.clientPlatform === "windows"}
                  popupContainer={popupContainer}
                  tooltipContainer={portalContainer}
                  configEditingDisabled={isBusy && busy !== "save"}
                  onConfigChange={handleConfigChange}
                />

                {/* 消息通知：每个渠道 item 占一半 */}
                <NotificationChannelsCard
                  config={config}
                  container={portalContainer}
                  popupContainer={popupContainer}
                  isBusy={isBusy}
                  onAddChannel={handleAddNotificationChannel}
                  onChannelChange={handleNotificationChannelChange}
                  onRequestRemoveChannel={handleRequestRemoveNotificationChannel}
                />
              </div>
            </>
          ),
          models: (active) => (
            <ModelSection
              active={active}
              config={config}
              currentProviderSnapshot={currentProviderSnapshot}
              officialAccountAvailable={status.officialAccountAvailable === true}
              popupContainer={popupContainer}
              modelState={modelState}
              dirty={dirty}
              isBusy={isBusy}
              busy={busy}
              showAccountUsageInHeader={config.showAccountUsageInHeader}
              onCacheValidMinutesChange={handleCacheValidMinutesChange}
              onSyncCurrentProvider={handleSyncCurrentProvider}
              onFetchRouteModels={handleFetchRouteModels}
              onToggleAccountUsage={handleToggleAccountUsage}
              onSaveOfficialRouteSettings={handleSaveOfficialRouteSettings}
              onSetDefaultModel={handleSetRouteDefaultModel}
              onSaveModelOrder={saveModelOrder}
              routerSessionDiagnosis={routerSessionDiagnosis}
              onMigrateRouterSessions={askMigrateRouterSessions}
              channelList={channelList}
              channelLoadError={channelLoadError}
              channelActionError={channelActionError}
              channelVersionConflict={channelVersionConflict}
              channelNotice={channelNotice}
              onSelectChannel={handleSelectChannel}
              onSetChannelDefaultModel={handleSetChannelDefaultModel}
              onRefreshChannels={handleRefreshChannels}
              officialAccountsRefreshKey={officialAccountsRefreshKey}
              onSwitchOfficialAccount={handleSwitchOfficialAccount}
              onOfficialAccountsChanged={handleOfficialAccountsChanged}
              onNotice={setNotice}
              onRequestConfirmation={setConfirmation}
            />
          ),
          prompt: (
            <PromptOptimizationCard
              config={config}
              currentProviderSnapshot={currentProviderSnapshot}
              officialAccountAvailable={status.officialAccountAvailable === true}
              isBusy={isBusy}
              popupContainer={popupContainer}
              onConfigChange={handleConfigChange}
              onNotice={setNotice}
            />
          ),
          subagents: (
            <SubagentPolicyCard
              config={config}
              popupContainer={popupContainer}
              tooltipContainer={portalContainer}
              isBusy={isBusy}
              subagentModelOptions={subagentModelOptions}
              onConfigChange={handleConfigChange}
              onSubagentOptimizationChange={handleSubagentOptimizationChange}
            />
          ),
          mcp: (active) => (
            <CodexExtensionsPage kind="mcp" active={active} request={extensionRequest} container={popupContainer} />
          ),
          skills: (active) => (
            <CodexExtensionsPage kind="skill" active={active} request={extensionRequest} container={popupContainer} />
          ),
          storageCleanup: (active) => (
            <StorageCleanupPage active={active} container={popupContainer} />
          ),
        }}
      />

      <div className={`notice-stack${saveBar ? " is-raised" : ""}`}>
        <ConfigApplyErrorToast
          active={overlayActive}
          configApply={status.configApply}
          configApplyError={configApplyError}
          onRetry={handleRetryConfigApply}
        />
        <NoticeToast
          autoDismissEnabled
          controller={noticeController}
        />
      </div>

      <ModelPickerDialog
        open={modelPickerVisible}
        isBusy={isBusy}
        busy={busy}
        container={portalContainer}
        customModelInput={customModelInput}
        modelInputError={modelInputError}
        modelSyncWarning={modelSyncWarning}
        autoReviewSupported={draftAutoReviewSupported}
        thirdPartyModelOptions={thirdPartyModelOptions}
        modelState={modelEditorState}
        draftModelSet={draftModelSet}
        draft1MModelSet={draft1MModelSet}
        draftModelContexts={draftModelContexts}
        onUpdateDraftModelContext={updateDraftModelContext}
        onToggleDraft1MModel={toggleDraft1MModel}
        manualThirdPartyModelKeys={draftManualThirdPartyModelKeys}
        onOpenChange={handleModelPickerOpenChange}
        onCustomModelInputChange={updateCustomModelInput}
        onAddCustomModel={addCustomModel}
        onToggleDraftModel={toggleDraftModel}
        onDeleteThirdPartyModel={deleteDraftThirdPartyModel}
        onAutoReviewSupportedChange={setDraftAutoReviewSupported}
        onSave={saveModelSelection}
        modelOrderMode={draftModelOrderMode}
        onMoveModel={moveDraftModel}
        onRestoreModelOrder={restoreDraftModelOrder}
      />

      <ConfirmationDialogHost
        container={portalContainer}
        controller={confirmationController}
      />

      <SystemSettingsDialog
        open={systemSettingsOpen}
        onOpenChange={setSystemSettingsOpen}
        container={portalContainer}
        appVersion={status.appVersion}
        codexAppVersion={status.codexAppVersion}
        codexAppPath={status.codexAppPath || config.codexAppPath}
        onRefreshStatus={refreshStatus}
        isBusy={isBusy}
        busy={busy}
        onRepairCodexConfig={askRepairCodexConfig}
        configRepairNotice={configRepairNotice}
        onOpenStorageCleanup={handleOpenStorageCleanup}
      />
    </main>
  );
  return embedded ? (
    <SettingsModalShell
      afterClose={onAfterClose}
      container={modalContainer}
      header={null}
      onCancel={handleCloseSettings}
      visible={modalVisible}
    >
      {appContent}
    </SettingsModalShell>
  ) : (
    appContent
  );
}
