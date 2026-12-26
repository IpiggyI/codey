import { memo, useEffect, useRef, useState } from "react";
import {
  IconAlertCircle, IconClipboard, IconClock, IconDownload, IconLogin2 as IconLogin, IconPlus, IconRefresh,
  IconSparkles, IconTrash, IconUserCheck,
} from "@tabler/icons-react";

import { invoke } from "./api";
import { errorText } from "./appUtils";
import type {
  Confirmation,
  Notice,
  OfficialAccount,
  OfficialAccountsResult,
  OfficialResetCredits,
  OfficialUsageWindow,
} from "./App.types";
import { Badge, Button, Dialog, DialogContent, DialogDescription, DialogFooter, DialogHeader, DialogTitle, Tooltip } from "./components/ui";
import { downloadResource } from "./features/codex-extensions/download";
import { createLoginSession, type AccountsCall, type UsageView } from "./officialAccountsRequests";
import { useOfficialAccountLoginPoll } from "./useOfficialAccountLoginPoll";
import { useOfficialAccounts } from "./useOfficialAccounts";

// 浏览器登录会话在后端 10 分钟后过期。
const LOGIN_VALID_MS = 10 * 60_000;
const MANUAL_CREDENTIAL_MAX_BYTES = 64 * 1024;
const SUBSCRIPTION_CACHE_MS = 15 * 60_000;
const SUBSCRIPTION_RETRY_MS = 60_000;
// 与页头一致：最近一次重置在 18 小时内过期时提示。
const RESET_CREDIT_EXPIRING_MS = 18 * 60 * 60_000;
// 官方只返回剩余次数，固定格数仅用于展示，不代表账号上限。
const RESET_CREDIT_PIPS = 8;

export const SWITCH_TIP = "切换会把 Codex 的登录改写为该账号，并需要重启 Codex 后生效";
export const SESSION_NOTICE =
  "已切换官方账号。在之前账号下开始的对话可能无法在新账号下继续；继续对话失败时，请新开对话。";

type LoginStart = {
  loginId: string;
  authUrl: string;
  browserOpened: boolean;
  // 回调端口无法监听时为 false，登录只能靠粘贴回调地址完成；callbackError 是后端给出的原因。
  callbackListening: boolean;
  callbackError: string | null;
  expiresAt: number;
};

type OfficialAccountCredentialExport = {
  fileName: string;
  content: string;
};

function loginDescription(login: LoginStart | null) {
  if (login?.callbackListening === false) {
    return "请在浏览器中打开下方链接并完成 ChatGPT 登录，然后把回调地址粘贴到下方提交。";
  }
  if (login?.browserOpened === false) {
    return "未能自动打开浏览器。请复制下方链接，在浏览器中打开并完成 ChatGPT 登录。";
  }
  return "已在浏览器打开 ChatGPT 登录页。完成登录后，账号会自动加入列表。";
}

export function normalizePlan(plan?: string) {
  const value = plan?.trim().toLowerCase() || "";
  const compact = value.replace(/[\s_$-]/g, "");
  if (compact === "pro100") return "prolite";
  if (compact === "pro200") return "pro";
  if (compact === "pro500") return "promax";
  if (compact === "5x" || compact === "pro5x") return "pro5x";
  if (compact === "pro20x") return "pro20x";
  return value;
}

export function isProPlan(plan?: string) {
  const p = normalizePlan(plan);
  return p === "prolite" || p === "pro" || p === "promax" || p === "pro5x" || p === "pro20x";
}

export function formatPlan(plan?: string) {
  const known: Record<string, string> = {
    free: "Free", plus: "Plus", prolite: "Pro 100", pro: "Pro 200", promax: "Pro 500",
    pro5x: "Pro 5x", pro20x: "Pro 20x", team: "Team", business: "Business", enterprise: "Enterprise", edu: "Edu",
  };
  const label = Object.prototype.hasOwnProperty.call(known, normalizePlan(plan)) ? known[normalizePlan(plan)] : undefined;
  return label ?? (plan?.trim() || "");
}

export function planTagClass(plan?: string) {
  const p = normalizePlan(plan);
  if (p === "plus") return "official-account-plan-badge is-plus";
  if (p === "prolite") return "official-account-plan-badge is-pro is-pro-100";
  if (p === "pro") return "official-account-plan-badge is-pro is-pro-200";
  if (p === "promax") return "official-account-plan-badge is-pro is-pro-500";
  if (p === "pro5x") return "official-account-plan-badge is-pro is-pro-100";
  if (p === "pro20x") return "official-account-plan-badge is-pro is-pro-200";
  if (p === "team" || p === "business" || p === "enterprise") return "official-account-plan-badge is-team";
  return "official-account-plan-badge is-default";
}

function windowLabel(minutes: number) {
  if (minutes === 300) return "5 小时";
  if (minutes === 10080) return "每周";
  if (minutes % 1440 === 0) return `${minutes / 1440} 天`;
  if (minutes % 60 === 0) return `${minutes / 60} 小时`;
  return `${minutes} 分钟`;
}

const pad2 = (value: number) => String(value).padStart(2, "0");

function formatTime(value: number | string) {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? String(value) : date.toLocaleString("zh-CN", { hour12: false });
}

const accountLabel = (account: OfficialAccount) => account.email?.trim() || account.accountId || account.id;

export type Subscription = { subscriptionExpiresAt: number | null; error?: string };
export type SubscriptionState = Subscription | "loading";

// 套餐到期时间的显示文案：null、已过期的时间戳不显示；查询失败只提示，不影响账号状态。
export function subscriptionExpiryText(state: SubscriptionState | undefined, nowMs = Date.now()) {
  if (state === undefined) return null;
  if (state === "loading") return "正在查询到期时间…";
  if (state.error) return "到期时间查询失败";
  const expiresAt = state.subscriptionExpiresAt;
  if (expiresAt === null || expiresAt * 1000 <= nowMs) return null;
  const date = new Date(expiresAt * 1000);
  const day = `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}`;
  return `套餐到期 ${day} ${pad2(date.getHours())}:${pad2(date.getMinutes())}`;
}

// 套餐到期时间按账号分别守卫：请求代次挡住旧响应，账号移除或更换后 forget 使在途请求作废。
// 成功结果缓存到换套餐、换账号记录或过期为止；失败后的重试间隔内，手动刷新也不重复请求官方。
export function createSubscriptionTracker(deps: {
  call: AccountsCall;
  onState: (accountId: string, state: SubscriptionState | null) => void;
  now?: () => number;
}) {
  const now = deps.now ?? Date.now;
  const requests = new Map<string, number>();
  const cache = new Map<string, { key: string; until: number; result: Subscription }>();
  const known = new Set<string>();
  let disposed = false;

  function settle(accountId: string, state: SubscriptionState | null) {
    if (state === null) known.delete(accountId);
    else known.add(accountId);
    deps.onState(accountId, state);
  }

  async function query(accountId: string, key: string, force: boolean) {
    if (disposed) return;
    const cached = cache.get(accountId);
    if (cached && cached.key === key && cached.until > now() && (!force || cached.result.error)) {
      settle(accountId, cached.result);
      return;
    }
    cache.delete(accountId);
    const request = (requests.get(accountId) ?? 0) + 1;
    requests.set(accountId, request);
    if (!known.has(accountId)) settle(accountId, "loading");
    let result: Subscription;
    try {
      const reply = await deps.call<{ subscriptionExpiresAt?: unknown }>("query_official_account_subscription", { accountId });
      const expiresAt = reply?.subscriptionExpiresAt;
      result = { subscriptionExpiresAt: typeof expiresAt === "number" && Number.isFinite(expiresAt) ? expiresAt : null };
    } catch (error) {
      result = { subscriptionExpiresAt: null, error: errorText(error) };
    }
    if (disposed || requests.get(accountId) !== request) return;
    const ttl = result.error ? SUBSCRIPTION_RETRY_MS : SUBSCRIPTION_CACHE_MS;
    const expiresAtMs = result.subscriptionExpiresAt === null ? Infinity : result.subscriptionExpiresAt * 1000;
    cache.set(accountId, { key, result, until: Math.min(now() + ttl, expiresAtMs) });
    settle(accountId, result);
  }

  function forget(accountId: string) {
    requests.set(accountId, (requests.get(accountId) ?? 0) + 1);
    cache.delete(accountId);
    if (known.has(accountId)) settle(accountId, null);
  }

  return {
    query,
    forget,
    dispose: () => {
      disposed = true;
    },
  };
}

// 账号额度查询成功后，按账号查询套餐到期时间：额度结果是新对象才触发，失效账号和 Free 套餐不查。
function useSubscriptions(active: boolean, accounts: OfficialAccount[] | null, usages: Record<string, UsageView>) {
  const [states, setStates] = useState<Record<string, SubscriptionState>>({});
  const tracker = useRef<ReturnType<typeof createSubscriptionTracker> | null>(null);
  const seen = useRef(new Map<string, UsageView>());
  // 手动刷新账号额度时登记，下一份额度结果到达时跳过到期时间的成功缓存。
  const forced = useRef(new Set<string>());

  useEffect(() => {
    const created = createSubscriptionTracker({
      call: invoke,
      onState: (accountId, state) => setStates((current) => {
        if (state !== null) return { ...current, [accountId]: state };
        const { [accountId]: _removed, ...rest } = current;
        return rest;
      }),
    });
    tracker.current = created;
    return () => {
      created.dispose();
      // 新的追踪器没有缓存，已处理过的额度结果需要重新触发查询。
      seen.current.clear();
    };
  }, []);

  useEffect(() => {
    const current = tracker.current;
    if (!current) return;
    const ids = new Set(accounts?.map((account) => account.id));
    for (const accountId of [...seen.current.keys()]) {
      if (ids.has(accountId)) continue;
      seen.current.delete(accountId);
      forced.current.delete(accountId);
      current.forget(accountId);
    }
    if (!active || !accounts) return;
    for (const account of accounts) {
      const usage = usages[account.id];
      if (!usage || seen.current.get(account.id) === usage) continue;
      seen.current.set(account.id, usage);
      const force = forced.current.delete(account.id);
      if (usage.status !== "ok") continue;
      const planType = usage.snapshot.planType || account.planType;
      if (account.invalid || normalizePlan(planType) === "free") {
        current.forget(account.id);
        continue;
      }
      void current.query(account.id, `${account.addedAt}:${normalizePlan(planType)}`, force);
    }
  }, [active, accounts, usages]);

  return {
    subscriptions: states,
    forceSubscription: (accountId: string) => {
      forced.current.add(accountId);
    },
  };
}

function formatSpecificResetTime(resetsAt?: number): { exact: string; relative: string } | null {
  if (!resetsAt) return null;
  const date = new Date(resetsAt * 1000);
  const now = new Date();
  const time = `${pad2(date.getHours())}:${pad2(date.getMinutes())}`;
  const remaining = resetsAt * 1000 - Date.now();
  let relative: string;
  if (remaining <= 0) {
    relative = "即将重置";
  } else {
    const hours = Math.floor(remaining / 3_600_000);
    if (hours >= 48) relative = `${Math.floor(hours / 24)} 天后`;
    else if (hours >= 1) relative = `${hours} 小时后`;
    else relative = `${Math.max(1, Math.floor(remaining / 60_000))} 分钟后`;
  }
  const sameDay = (left: Date, right: Date) =>
    left.getFullYear() === right.getFullYear() && left.getMonth() === right.getMonth() && left.getDate() === right.getDate();
  const tomorrow = new Date(now);
  tomorrow.setDate(tomorrow.getDate() + 1);
  let dateLabel: string;
  if (sameDay(date, now)) dateLabel = "今天 ";
  else if (sameDay(date, tomorrow)) dateLabel = "明天 ";
  else if (date.getFullYear() === now.getFullYear()) dateLabel = `${date.getMonth() + 1}月${date.getDate()}日 `;
  else dateLabel = `${date.getFullYear()}/${date.getMonth() + 1}/${date.getDate()} `;
  return { exact: `${dateLabel}${time}`, relative };
}

// 短时窗口固定在左栏、长周期窗口固定在右栏，多个账号的同类额度上下对齐。
function usageSlots(snapshot: { primary?: OfficialUsageWindow; secondary?: OfficialUsageWindow }): [OfficialUsageWindow | null, OfficialUsageWindow | null] {
  const windows = [snapshot.primary, snapshot.secondary]
    .filter((window): window is OfficialUsageWindow => Boolean(window))
    .sort((left, right) => left.windowMinutes - right.windowMinutes);
  if (windows.length !== 1) return [windows[0] ?? null, windows[1] ?? null];
  return windows[0].windowMinutes < 1440 ? [windows[0], null] : [null, windows[0]];
}

function resetCreditsOf(usage: UsageView | undefined): OfficialResetCredits | null {
  const credits = usage?.status === "ok" ? usage.snapshot.resetCredits : undefined;
  return credits && Number.isFinite(credits.availableCount) ? credits : null;
}

export function resetCreditExpiries(credits: OfficialResetCredits, nowMs = Date.now()) {
  const expiries = credits.expiresAt?.length ? credits.expiresAt : credits.nextExpiresAt ? [credits.nextExpiresAt] : [];
  return expiries.filter((expiresAt) => expiresAt * 1000 > nowMs).sort((left, right) => left - right);
}

function ResetCreditsTip({ count, expiries, isExpiring }: {
  count: number; expiries: number[]; isExpiring: (expiresAt?: number) => boolean;
}) {
  const unknown = Math.max(0, count - expiries.length);
  return (
    <div className="official-account-credits-tip">
      <strong>可手动重置 {count} 次</strong>
      {expiries.length > 0 ? (
        <ul>
          {expiries.map((expiresAt, index) => {
            const info = formatSpecificResetTime(expiresAt);
            return (
              <li key={`${expiresAt}-${index}`} className={isExpiring(expiresAt) ? "is-expiring" : undefined}>
                <span>{info?.exact}</span>
                <span>{info?.relative}过期</span>
              </li>
            );
          })}
        </ul>
      ) : null}
      {unknown > 0 ? <small>{expiries.length > 0 ? `另有 ${unknown} 次未提供` : "官方暂未提供"}过期时间</small> : null}
    </div>
  );
}

function ResetCreditsCell({ credits }: { credits: OfficialResetCredits }) {
  const now = Date.now();
  const count = Math.max(0, Math.round(credits.availableCount));
  const expiries = resetCreditExpiries(credits, now);
  const isExpiring = (expiresAt?: number) => expiresAt !== undefined && expiresAt * 1000 - now <= RESET_CREDIT_EXPIRING_MS;
  const next = formatSpecificResetTime(expiries[0]);
  const foot = count === 0 ? "暂无可用" : next ? `最近 ${next.relative}过期` : "过期时间未知";
  const cell = (
    <div className={`official-account-meter official-account-credits${count === 0 ? " is-none" : isExpiring(expiries[0]) ? " is-expiring" : ""}`}>
      <div className="official-account-meter-head">
        <span className="official-account-meter-label">重置次数</span>
        <span className="official-account-meter-value">{count}<small className="is-suffix">次</small></span>
      </div>
      <div className="official-account-credit-pips" aria-hidden="true">
        {Array.from({ length: RESET_CREDIT_PIPS }, (_, index) => (
          <span key={index} className={index >= count ? "is-empty" : isExpiring(expiries[index]) ? "is-expiring" : undefined} />
        ))}
      </div>
      <div className="official-account-meter-foot"><span className="official-account-meter-time">{foot}</span></div>
    </div>
  );
  if (count === 0) return cell;
  return (
    <Tooltip content={<ResetCreditsTip count={count} expiries={expiries} isExpiring={isExpiring} />} delay={150}>
      {cell}
    </Tooltip>
  );
}

function UsageMeter({ window }: { window: OfficialUsageWindow }) {
  const usedPercent = Math.round(window.usedPercent);
  const remainingPercent = Math.max(0, Math.min(100, 100 - usedPercent));
  const resetInfo = formatSpecificResetTime(window.resetsAt);
  const label = windowLabel(window.windowMinutes);
  const tone = remainingPercent <= 10 ? "is-danger" : remainingPercent <= 30 ? "is-warning" : "is-normal";
  const title = window.resetsAt
    ? `重置时间：${formatTime(window.resetsAt * 1000)}（已消耗 ${usedPercent}%，剩余 ${remainingPercent}%）`
    : `已消耗 ${usedPercent}%，剩余 ${remainingPercent}%`;
  return (
    <div className={`official-account-meter ${tone}`} title={title}>
      <div className="official-account-meter-head">
        <span className="official-account-meter-label">{label}</span>
        <span className="official-account-meter-value">
          <small>剩余</small>
          {remainingPercent}%
        </span>
      </div>
      <div
        className="official-account-meter-track"
        role="meter"
        aria-label={`${label}剩余额度`}
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={remainingPercent}
      >
        <div className="official-account-meter-fill" style={{ width: `${remainingPercent}%` }} />
      </div>
      <div className="official-account-meter-foot">
        {resetInfo ? (
          <>
            <span className="official-account-meter-reset">
              <IconClock size={11} aria-hidden="true" />
              <span>{resetInfo.relative === "即将重置" ? resetInfo.relative : `${resetInfo.relative}重置`}</span>
            </span>
            <span className="official-account-meter-time">{resetInfo.exact}</span>
          </>
        ) : (
          <span className="official-account-meter-time">暂无重置信息</span>
        )}
      </div>
    </div>
  );
}

function UsageLine({ usage, loading, onRetry }: { usage: UsageView | undefined; loading: boolean; onRetry?: () => void }) {
  if (!usage) {
    if (!loading) return <small className="official-account-usage is-muted">尚未读取账号额度</small>;
    return (
      <div className="official-account-usage-grid" role="status">
        <span className="sr-only">正在读取账号额度…</span>
        {[0, 1].map((index) => (
          <div key={index} className="official-account-meter is-skeleton" aria-hidden="true">
            <span className="official-account-skeleton-line" />
            <div className="official-account-meter-track" />
            <span className="official-account-skeleton-line is-short" />
          </div>
        ))}
      </div>
    );
  }
  if (usage.status === "error") {
    return (
      <small className="official-account-usage is-muted">
        <IconAlertCircle size={12} className="official-account-usage-error-icon" aria-hidden="true" />
        <span>{usage.message}</span>
        {onRetry ? (
          <button type="button" className="official-account-usage-action" onClick={onRetry}>重试</button>
        ) : null}
      </small>
    );
  }
  const slots = usageSlots(usage.snapshot);
  const credits = resetCreditsOf(usage);
  const hasWindows = Boolean(slots[0] || slots[1]);
  if (!hasWindows && !credits) return <small className="official-account-usage is-muted">官方未返回额度窗口</small>;
  return (
    <div className="official-account-usage-grid">
      {hasWindows ? slots.map((window, index) =>
        window
          ? <UsageMeter key={`${window.windowMinutes}-${index}`} window={window} />
          : <div key={`empty-${index}`} className="official-account-meter is-empty" aria-hidden="true" />,
      ) : <small className="official-account-usage is-muted is-span-windows">官方未返回额度窗口</small>}
      {credits ? <ResetCreditsCell credits={credits} /> : null}
    </div>
  );
}

export type OfficialAccountsPanelProps = {
  active: boolean;
  disabled: boolean;
  refreshKey: number;
  popupContainer: HTMLElement | null;
  // 由 App 在 Codex 运行时先确认重启，再在操作锁内执行切换并接纳配置；
  // 后端切换成功时返回账号列表，取消或失败时返回 null。
  onSwitch: (accountId: string) => Promise<OfficialAccountsResult | null>;
  // 添加、导入或移除账号后调用，用于刷新渠道列表。
  onAccountsChanged: () => void;
  onNotice: (notice: Notice) => void;
  onRequestConfirmation: (confirmation: Confirmation) => void;
};

function OfficialAccountsPanelComponent({
  active,
  disabled: externallyDisabled,
  refreshKey,
  popupContainer,
  onSwitch,
  onAccountsChanged,
  onNotice,
  onRequestConfirmation,
}: OfficialAccountsPanelProps) {
  const { view, loadError, accountSwitched, usages, usageLoading, apply, refresh, refreshUsage } =
    useOfficialAccounts({ active, refreshKey });
  const { subscriptions, forceSubscription } = useSubscriptions(active, view?.accounts ?? null, usages);
  const [pending, setPending] = useState<string | null>(null);
  const [login, setLogin] = useState<LoginStart | null>(null);
  // 关闭登录对话框或卸载面板时递增，使在途的开始登录请求作废。
  const [loginAttempt] = useState(() => ({ current: 0 }));
  const [loginError, setLoginError] = useState("");
  // 轮询成功、提交回调地址成功和关闭对话框谁先到谁收尾，之后到达的结果被忽略。
  const [loginSession] = useState(createLoginSession);
  const [callbackInput, setCallbackInput] = useState("");
  const [callbackError, setCallbackError] = useState("");
  const [callbackSubmitting, setCallbackSubmitting] = useState(false);
  const [manualOpen, setManualOpen] = useState(false);
  const [manualInput, setManualInput] = useState("");
  const [manualError, setManualError] = useState("");
  const [manualFileReading, setManualFileReading] = useState(false);
  const [manualFileName, setManualFileName] = useState("");
  // 重新选择文件、编辑输入、关闭对话框或卸载面板时递增，使在途的文件读取作废。
  const [manualFileRead] = useState(() => ({ current: 0 }));
  const manualFileInput = useRef<HTMLInputElement | null>(null);
  const disabled = externallyDisabled || pending !== null;
  const switchDisabledReason = view?.switchDisabledReason ?? null;

  const accountsChanged = (result: OfficialAccountsResult) => {
    apply(result);
    onAccountsChanged();
  };

  useOfficialAccountLoginPoll({
    loginId: login?.loginId,
    onSuccess: (result) => {
      const loginId = loginSession.active();
      if (loginId === null || !loginSession.finish(loginId)) return;
      accountsChanged(result);
      setLogin(null);
      onNotice({ tone: "success", text: "官方账号已添加" });
    },
    onFailure: (message) => {
      if (loginSession.active() !== null) setLoginError(message);
    },
  });

  useEffect(() => () => {
    loginAttempt.current += 1;
    manualFileRead.current += 1;
  }, [loginAttempt, manualFileRead]);

  async function cancelLogin(loginId: string) {
    try {
      await invoke("cancel_official_account_login", { loginId });
    } catch (error) {
      onNotice({ tone: "info", text: `取消登录失败，登录会话会在过期后自动失效：${errorText(error)}` });
    }
  }

  async function startLogin() {
    const attempt = ++loginAttempt.current;
    setPending("login");
    setLoginError("");
    setCallbackInput("");
    setCallbackError("");
    try {
      const result = await invoke<Omit<LoginStart, "expiresAt">>("start_official_account_login");
      if (attempt !== loginAttempt.current) {
        // 请求返回前已关闭对话框：不再打开，并释放后端的登录会话。
        await cancelLogin(result.loginId);
        return;
      }
      loginSession.begin(result.loginId);
      setLogin({ ...result, expiresAt: Date.now() + LOGIN_VALID_MS });
    } catch (error) {
      onNotice({ tone: "error", text: errorText(error) });
    } finally {
      setPending(null);
    }
  }

  async function closeLogin() {
    const current = login;
    loginAttempt.current += 1;
    loginSession.clear();
    setLogin(null);
    setLoginError("");
    setCallbackError("");
    if (current) await cancelLogin(current.loginId);
  }

  async function copyAuthUrl() {
    if (!login) return;
    try {
      await navigator.clipboard.writeText(login.authUrl);
      onNotice({ tone: "success", text: "已复制登录链接" });
    } catch {
      onNotice({ tone: "info", text: "无法访问剪贴板，请手动复制登录链接" });
    }
  }

  // 提交成功与轮询成功等价；失败只在对话框内显示原因，登录保持打开，可以重新粘贴。
  async function submitCallback() {
    const current = login;
    const callbackUrl = callbackInput.trim();
    if (!current || !callbackUrl || callbackSubmitting) return;
    setCallbackSubmitting(true);
    setCallbackError("");
    try {
      const result = await invoke<OfficialAccountsResult>("submit_official_account_login_callback", {
        loginId: current.loginId,
        callbackUrl,
      });
      // 账号已经由后端写入；对话框已被关闭或已由轮询收尾时只同步列表。
      accountsChanged(result);
      if (loginSession.finish(current.loginId)) {
        setLogin(null);
        onNotice({ tone: "success", text: "官方账号已添加" });
      }
    } catch (error) {
      if (loginSession.active() === current.loginId) setCallbackError(errorText(error));
    } finally {
      setCallbackSubmitting(false);
    }
  }

  async function runAccountCommand(
    name: string,
    command: "import_current_codex_login" | "import_official_account_credential" | "remove_official_account",
    args: Record<string, unknown>,
    success: string,
  ) {
    setPending(name);
    try {
      accountsChanged(await invoke<OfficialAccountsResult>(command, args));
      onNotice({ tone: "success", text: success });
      return null;
    } catch (error) {
      return errorText(error);
    } finally {
      setPending(null);
    }
  }

  async function importCurrent() {
    const error = await runAccountCommand("import", "import_current_codex_login", {}, "已导入 Codex 当前登录的官方账号");
    if (error) onNotice({ tone: "error", text: error });
  }

  function cancelManualFileRead() {
    manualFileRead.current += 1;
    setManualFileReading(false);
    setManualFileName("");
  }

  function openManual() {
    cancelManualFileRead();
    setManualError("");
    setManualInput("");
    setManualOpen(true);
  }

  function closeManual() {
    if (pending === "manual") return;
    cancelManualFileRead();
    setManualOpen(false);
  }

  async function readManualFile(file: File) {
    const request = ++manualFileRead.current;
    setManualError("");
    setManualFileName("");
    setManualInput("");
    setManualFileReading(true);
    try {
      if (!file.name.toLowerCase().endsWith(".json")) {
        throw new Error("请选择 .json 格式的账号文件");
      }
      if (file.size > MANUAL_CREDENTIAL_MAX_BYTES) {
        throw new Error("账号文件不能超过 64 KiB");
      }
      const content = await file.text();
      if (request !== manualFileRead.current) return;
      setManualInput(content);
      setManualFileName(file.name);
    } catch (error) {
      if (request === manualFileRead.current) {
        setManualError(error instanceof Error ? error.message : `无法读取账号文件：${errorText(error)}`);
      }
    } finally {
      if (request === manualFileRead.current) setManualFileReading(false);
    }
  }

  async function submitManual() {
    const credential = manualInput.trim();
    if (manualFileReading) return;
    if (!credential) {
      setManualError("请粘贴刷新令牌或 OAuth JSON");
      return;
    }
    setManualError("");
    const error = await runAccountCommand("manual", "import_official_account_credential", { credential }, "官方账号已添加");
    if (error) {
      setManualError(error);
      return;
    }
    cancelManualFileRead();
    setManualOpen(false);
    setManualInput("");
  }

  // 导出内容含登录凭据：只在本函数内交给下载，不进入状态、日志或界面。
  async function exportAccount(account: OfficialAccount) {
    setPending(`export:${account.id}`);
    try {
      const result = await invoke<OfficialAccountCredentialExport>(
        "export_official_account_credential",
        { accountId: account.id },
      );
      if (
        typeof result.fileName !== "string"
        || result.fileName.trim() === ""
        || typeof result.content !== "string"
        || result.content.trim() === ""
      ) {
        throw new Error("账号文件内容无效，请重试");
      }
      downloadResource(result.fileName, result.content, "application/json;charset=utf-8");
      onNotice({ tone: "success", text: "账号文件已导出，请妥善保管，不要分享给他人" });
    } catch (error) {
      onNotice({ tone: "error", text: errorText(error) });
    } finally {
      setPending(null);
    }
  }

  function askRemove(account: OfficialAccount) {
    onRequestConfirmation({
      action: "delete-official-account",
      title: `移除官方账号「${accountLabel(account)}」？`,
      description: account.isDefault
        ? "它是 Codex 当前登录的账号。移除只删除账号库中的记录，不会退出 Codex 登录，也不会自动切换到其他账号。"
        : "移除后需要重新添加，才能再切换到该账号。",
      confirmLabel: "移除账号",
      run: () => {
        void (async () => {
          const error = await runAccountCommand(`remove:${account.id}`, "remove_official_account", { accountId: account.id }, "官方账号已移除");
          if (error) onNotice({ tone: "error", text: error });
        })();
      },
    });
  }

  async function switchTo(account: OfficialAccount) {
    setPending(`switch:${account.id}`);
    try {
      const result = await onSwitch(account.id);
      if (result) {
        apply(result);
      } else {
        // 使用者取消或切换失败；失败的原因可能是账号状态已变化，重新读取列表。
        await refresh();
      }
    } catch (error) {
      onNotice({ tone: "error", text: errorText(error) });
    } finally {
      setPending(null);
    }
  }

  const accounts = view?.accounts ?? null;

  // 手动刷新同时重查套餐到期时间。
  function refreshAccountUsage(accountId: string) {
    forceSubscription(accountId);
    void refreshUsage(accountId);
  }

  return (
    <aside className="current-provider-snapshot official-accounts-panel" aria-label="官方账号">
      <div className="official-accounts-header">
        <div className="official-accounts-heading-text">
          <strong className="official-accounts-title">官方账号{accounts && accounts.length > 0 ? `（${accounts.length} 个）` : ""}</strong>
          <small className="official-accounts-subtitle">
            保存多个 ChatGPT 官方账号，查看每个账号的账号额度和套餐到期时间，并切换 Codex 当前登录的账号。每个官方账号也是一个渠道。
          </small>
        </div>
        <div className="official-accounts-actions">
          <Button
            variant="link"
            color="primary"
            size="xs"
            title="把 Codex 里已登录的 ChatGPT 账号加入列表"
            disabled={disabled || switchDisabledReason !== null}
            loading={pending === "import"}
            onPress={() => void importCurrent()}
          >
            <IconLogin size={13} aria-hidden="true" />
            <span>导入当前登录</span>
          </Button>
          <Button
            variant="link"
            color="primary"
            size="xs"
            title="粘贴刷新令牌、OAuth JSON，或选择账号文件"
            disabled={disabled}
            onPress={openManual}
          >
            <IconClipboard size={13} aria-hidden="true" />
            <span>粘贴凭据</span>
          </Button>
          <Button size="xs" disabled={disabled} loading={pending === "login"} onPress={() => void startLogin()}>
            <IconPlus size={13} aria-hidden="true" />
            <span>浏览器登录添加</span>
          </Button>
        </div>
      </div>

      {switchDisabledReason ? (
        <p role="alert" className="official-accounts-note is-warning">{switchDisabledReason}</p>
      ) : null}
      {accountSwitched ? (
        <p role="status" className="official-accounts-note is-warning">{SESSION_NOTICE}</p>
      ) : null}
      {loadError ? (
        <div role="alert" className="official-accounts-note is-error">
          <span className="min-w-0 flex-1">{loadError}</span>
          <Button variant="outline" size="xs" disabled={disabled} onPress={() => void refresh()}>重新读取</Button>
        </div>
      ) : null}
      {!accounts && !loadError ? <small className="official-accounts-empty" role="status">正在读取官方账号…</small> : null}
      {accounts && accounts.length === 0 ? (
        <div className="official-accounts-empty">
          <strong>尚未添加官方账号</strong>
          <span>添加后，每个官方账号都会作为一个渠道出现在渠道列表中。</span>
        </div>
      ) : null}

      {accounts && accounts.length > 0 ? (
        <ul className={`official-account-list${accounts.some((account) => resetCreditsOf(usages[account.id])) ? " has-reset-credits" : ""}`}>
          {accounts.map((account) => {
            const label = accountLabel(account);
            const usage = usages[account.id];
            // 账号额度返回的套餐比账号记录里的更新。
            const planType = (usage?.status === "ok" ? usage.snapshot.planType : undefined) || account.planType;
            const plan = formatPlan(planType);
            const loading = usageLoading[account.id] === true;
            const switchable = !account.isDefault && !account.invalid;
            const subscription = account.invalid ? undefined : subscriptions[account.id];
            const expiry = subscriptionExpiryText(subscription);
            const initial = (label.match(/[\p{L}\p{N}]/u)?.[0] ?? "?").toUpperCase();
            return (
              <li
                key={account.id}
                className={`official-account-item${account.isDefault ? " is-default" : ""}${account.invalid ? " is-invalid" : ""}`}
              >
                <div className="official-account-identity">
                  <span className="official-account-avatar" aria-hidden="true">{initial}</span>
                  <div className="official-account-main">
                    <div className="official-account-line">
                      <strong title={label}>{label}</strong>
                    </div>
                    <div className="official-account-tags">
                      {account.isDefault ? (
                        <span
                          className={`official-account-default-corner${account.invalid ? " is-invalid" : view?.officialAccountAvailable ? " is-ready" : " is-pending"}`}
                          title={view?.officialAccountAvailable ? "Codex 当前以此账号登录" : "Codex 当前没有登录，重启后以此账号登录"}
                        >
                          {view?.officialAccountAvailable ? "当前账号" : "当前账号（未登录）"}
                        </span>
                      ) : null}
                      {plan ? (
                        <span className={planTagClass(planType)}>
                          {isProPlan(planType) ? (
                            <IconSparkles size={11} stroke={2.2} className="official-account-plan-icon" aria-hidden="true" />
                          ) : null}
                          <span>{plan}</span>
                        </span>
                      ) : null}
                      {account.invalid ? <Badge variant="destructive">已失效</Badge> : null}
                    </div>
                    {expiry ? (
                      <small
                        className="official-account-expiry"
                        title={typeof subscription === "object" ? subscription.error : undefined}
                      >
                        {expiry}
                      </small>
                    ) : null}
                    {account.lastRefresh ? (
                      <small className="official-account-expiry">上次刷新：{formatTime(account.lastRefresh)}</small>
                    ) : null}
                  </div>
                </div>
                <div className="official-account-usage-container">
                  {account.invalid ? (
                    <small className="official-account-usage is-error">
                      <IconAlertCircle size={12} className="official-account-usage-error-icon" aria-hidden="true" />
                      <span>账号凭据已失效，不再查询账号额度；请移除后重新添加。</span>
                    </small>
                  ) : (
                    <UsageLine
                      usage={usage}
                      loading={loading}
                      onRetry={loading || disabled ? undefined : () => refreshAccountUsage(account.id)}
                    />
                  )}
                </div>
                <div className="official-account-controls">
                  {switchable ? (
                    <Button
                      variant="link"
                      size="icon-sm"
                      className="official-account-set-default-btn"
                      title={SWITCH_TIP}
                      aria-label="切换到此账号"
                      disabled={disabled || switchDisabledReason !== null}
                      loading={pending === `switch:${account.id}`}
                      onPress={() => void switchTo(account)}
                    >
                      <IconUserCheck size={14} aria-hidden="true" />
                    </Button>
                  ) : null}
                  {!account.invalid ? (
                    <Button
                      variant="link"
                      size="icon-sm"
                      className="official-account-usage-refresh-btn"
                      title={loading ? "正在刷新账号额度…" : "刷新账号额度和套餐到期时间"}
                      aria-label="刷新账号额度"
                      aria-busy={loading}
                      disabled={disabled || loading}
                      onPress={() => refreshAccountUsage(account.id)}
                    >
                      <IconRefresh size={14} className={loading ? "animate-spin" : undefined} aria-hidden="true" />
                    </Button>
                  ) : null}
                  <Button
                    variant="link"
                    size="icon-sm"
                    className="official-account-export-btn"
                    title="导出账号文件；文件含登录凭据，请妥善保管"
                    aria-label="导出账号文件"
                    disabled={disabled}
                    loading={pending === `export:${account.id}`}
                    onPress={() => void exportAccount(account)}
                  >
                    <IconDownload size={14} aria-hidden="true" />
                  </Button>
                  <Button
                    variant="link"
                    color="danger"
                    size="icon-sm"
                    className="official-account-delete-btn"
                    title="移除账号"
                    aria-label="移除"
                    disabled={disabled}
                    loading={pending === `remove:${account.id}`}
                    onPress={() => askRemove(account)}
                  >
                    <IconTrash size={14} aria-hidden="true" />
                  </Button>
                </div>
              </li>
            );
          })}
        </ul>
      ) : null}

      <Dialog open={login !== null} onOpenChange={(open) => { if (!open) void closeLogin(); }}>
        <DialogContent container={popupContainer}>
          <DialogHeader>
            <DialogTitle>添加官方账号</DialogTitle>
            <DialogDescription>{loginDescription(login)}</DialogDescription>
          </DialogHeader>
          <div className="grid gap-2">
            {login?.callbackListening === false ? (
              <small role="alert" className="text-xs text-[var(--codey-amber)]">
                无法自动完成登录{login.callbackError ? `：${login.callbackError}` : ""}
              </small>
            ) : null}
            {login ? (
              <code className="block select-text break-all rounded bg-[var(--codey-surface-sunken)] p-2 text-xs">{login.authUrl}</code>
            ) : null}
            {login && !loginError ? (
              <div className="grid gap-1">
                <small className="text-xs text-[var(--codey-muted)]">
                  在浏览器中完成授权后，浏览器会跳转到以 http://localhost:1455/auth/callback 开头的地址。
                  如果该页面没有自动完成，或打不开，请从浏览器地址栏复制完整地址，粘贴到下方。
                </small>
                <textarea
                  aria-label="回调地址"
                  autoComplete="off"
                  className="min-h-[72px] resize-y font-mono text-xs"
                  disabled={callbackSubmitting}
                  placeholder="http://localhost:1455/auth/callback?code=…"
                  spellCheck={false}
                  value={callbackInput}
                  onChange={(event) => {
                    setCallbackInput(event.target.value);
                    if (callbackError) setCallbackError("");
                  }}
                />
                {callbackError ? <small role="alert" className="text-xs text-[var(--codey-red)]">{callbackError}</small> : null}
                <div>
                  <Button
                    variant={login.callbackListening === false ? undefined : "outline"}
                    size="sm"
                    disabled={callbackInput.trim() === "" || callbackSubmitting}
                    loading={callbackSubmitting}
                    onPress={() => void submitCallback()}
                  >
                    提交回调地址
                  </Button>
                </div>
              </div>
            ) : null}
            {loginError ? (
              <small role="alert" className="text-xs text-[var(--codey-red)]">{loginError}</small>
            ) : login ? (
              <small className="text-xs text-[var(--codey-muted)]">等待浏览器完成登录。登录链接在 {formatTime(login.expiresAt)} 前有效。</small>
            ) : null}
          </div>
          <DialogFooter>
            <Button variant="outline" size="sm" onPress={() => void copyAuthUrl()}>复制登录链接</Button>
            {loginError ? (
              <Button size="sm" disabled={pending === "login"} onPress={() => void startLogin()}>重新开始</Button>
            ) : (
              <Button variant="secondary" size="sm" onPress={() => void closeLogin()}>取消</Button>
            )}
          </DialogFooter>
        </DialogContent>
      </Dialog>

      <Dialog open={manualOpen} onOpenChange={(open) => { if (!open) closeManual(); }}>
        <DialogContent container={popupContainer}>
          <DialogHeader>
            <DialogTitle>粘贴官方账号凭据</DialogTitle>
            <DialogDescription>
              粘贴刷新令牌或 OAuth JSON，也可以选择其他 Codey 导出的账号文件。只有刷新令牌时，Codey 会向官方换取登录。
            </DialogDescription>
          </DialogHeader>
          <div className="grid gap-2">
            <div className="flex flex-wrap items-center gap-2">
              <Button
                variant="outline"
                size="sm"
                disabled={pending === "manual" || manualFileReading}
                loading={manualFileReading}
                onPress={() => manualFileInput.current?.click()}
              >
                {manualFileReading ? "正在读取" : "选择账号文件"}
              </Button>
              <small className="text-[11px] text-[var(--codey-muted)]">仅支持 .json，最多 64 KiB</small>
              <input
                ref={manualFileInput}
                type="file"
                accept=".json,application/json"
                className="sr-only"
                aria-label="选择 Codey 导出的账号文件"
                disabled={pending === "manual" || manualFileReading}
                onChange={(event) => {
                  const file = event.target.files?.[0];
                  event.target.value = "";
                  if (file) void readManualFile(file);
                }}
              />
            </div>
            <textarea
              aria-label="刷新令牌或 OAuth JSON"
              autoComplete="off"
              className="min-h-[148px] resize-y font-mono text-xs"
              disabled={pending === "manual"}
              placeholder="刷新令牌或 OAuth JSON"
              spellCheck={false}
              value={manualInput}
              onChange={(event) => {
                if (manualFileReading) cancelManualFileRead();
                setManualFileName("");
                setManualInput(event.target.value);
                if (manualError) setManualError("");
              }}
            />
            {manualFileName ? (
              <small role="status" className="break-all text-[11px] text-[var(--codey-green)]">
                已载入 {manualFileName}，请检查内容后添加
              </small>
            ) : null}
            {manualError ? <small role="alert" className="text-xs text-[var(--codey-red)]">{manualError}</small> : null}
          </div>
          <DialogFooter>
            <Button variant="outline" size="sm" disabled={pending === "manual"} onPress={closeManual}>取消</Button>
            <Button
              size="sm"
              disabled={disabled || manualFileReading || manualInput.trim() === ""}
              loading={pending === "manual"}
              onPress={() => void submitManual()}
            >
              添加
            </Button>
          </DialogFooter>
        </DialogContent>
      </Dialog>
    </aside>
  );
}

export const OfficialAccountsPanel = memo(OfficialAccountsPanelComponent);
