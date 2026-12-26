use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result};
#[cfg(test)]
use codey_runtime_core::bridge::install_bridge;
use codey_runtime_core::bridge::{
    BridgeHandler, BridgeInstallOptions, BridgePumpHandle, bridge_health_check_script,
    install_bridge_with_options,
};
use codey_runtime_core::cdp::{CdpTarget, list_targets, pick_injectable_codex_page_target};
use serde::{Deserialize, Serialize};

use crate::error_log;

#[cfg(any(windows, test))]
mod app_quit;
#[cfg(windows)]
pub(crate) use app_quit::request_app_quit;

const SETTINGS_OVERLAY_LOAD_PATH: &str = "/internal/codey/settings-overlay/load";
const SESSION_TOOLS_LOAD_PATH: &str = "/internal/codey/session-tools/load";
const CDP_INJECTION_TIMEOUT: Duration = Duration::from_secs(30);
/// 关闭失效桥接所需的最少剩余时间；不足时直接释放，保留已取得的校验错误。
const BRIDGE_CLOSE_RESERVED: Duration = Duration::from_secs(3);
const READINESS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const READINESS_PROBE_MIN_BUDGET: Duration = Duration::from_millis(500);
const MINIMUM_VERIFICATION_BUDGET: Duration = Duration::from_millis(3100);
const PREFETCH_HANDOFF_BUDGET: Duration = Duration::from_secs(8);
const INJECTION_FINISH_MARGIN: Duration = Duration::from_millis(100);
const CODEY_BRIDGE_SCRIPT: &str = include_str!("../../dist-overlay/inject/codey-bridge.js");
const MODEL_WHITELIST_INJECT_SCRIPT: &str =
    include_str!("../../dist-overlay/inject/model-whitelist-inject.js");
const RENDERER_INJECT_SCRIPT: &str = concat!(
    include_str!("../../dist-overlay/inject/default-chinese-locale.js"),
    "\n",
    include_str!("../../dist-overlay/inject/renderer-inject.js")
);
const CODEY_SESSION_TOOLS_SCRIPT: &str = include_str!("../../dist-overlay/inject/codey-inject.js");
const PET_CONTROL_SHIELD_SCRIPT: &str =
    include_str!("../../dist-overlay/inject/pet-control-shield.js");
const SECURITY_WARNING_SHIELD_SCRIPT: &str =
    include_str!("../../dist-overlay/inject/security-warning-shield.js");
pub(crate) const SETTINGS_OVERLAY_SCRIPT: &str =
    include_str!("../../dist-overlay/codey-overlay.js");
const PROMPT_OPTIMIZE_SCRIPT: &str = include_str!("../../dist-overlay/inject/prompt-optimize.js");
const CONVERSATION_STATS_SCRIPT: &str =
    include_str!("../../dist-overlay/inject/conversation-stats-inject.js");
const QUOTA_UNLOCK_SCRIPT: &str = include_str!("../../dist-overlay/inject/quota-unlock.js");
const MAX_INJECTION_ERROR_CHARS: usize = 500;
const MAX_INJECTION_DETAIL_CHARS: usize = 2000;
static SETTINGS_OVERLAY_LOAD_SCRIPT: OnceLock<Arc<str>> = OnceLock::new();
static SESSION_TOOLS_LOAD_SCRIPT: OnceLock<Arc<str>> = OnceLock::new();

#[derive(Clone, Copy, Debug)]
#[repr(u8)]
enum InjectionPhase {
    DiscoverTargets,
    SelectTarget,
    InstallBridge,
    VerifyReadiness,
    ReadStatuses,
}

impl InjectionPhase {
    fn from_raw(value: u8) -> Self {
        match value {
            value if value == Self::SelectTarget as u8 => Self::SelectTarget,
            value if value == Self::InstallBridge as u8 => Self::InstallBridge,
            value if value == Self::VerifyReadiness as u8 => Self::VerifyReadiness,
            value if value == Self::ReadStatuses as u8 => Self::ReadStatuses,
            _ => Self::DiscoverTargets,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::DiscoverTargets => "枚举 CDP 页面",
            Self::SelectTarget => "选择 Codex renderer",
            Self::InstallBridge => "安装 CDP bridge 与注入脚本",
            Self::VerifyReadiness => "确认页面注入就绪",
            Self::ReadStatuses => "读取注入状态",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::DiscoverTargets => "discoverTargets",
            Self::SelectTarget => "selectTarget",
            Self::InstallBridge => "installBridge",
            Self::VerifyReadiness => "verifyReadiness",
            Self::ReadStatuses => "readStatuses",
        }
    }
}

const INJECTION_PHASES: [InjectionPhase; 5] = [
    InjectionPhase::DiscoverTargets,
    InjectionPhase::SelectTarget,
    InjectionPhase::InstallBridge,
    InjectionPhase::VerifyReadiness,
    InjectionPhase::ReadStatuses,
];

#[derive(Clone)]
struct InjectionScriptDescriptor {
    id: String,
    name: String,
    source: &'static str,
    visibility: InjectionScriptVisibility,
    probe: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InjectionScriptVisibility {
    Feature,
    Internal,
}

impl InjectionScriptVisibility {
    fn as_str(self) -> &'static str {
        match self {
            Self::Feature => "feature",
            Self::Internal => "internal",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InjectionScriptStatus {
    pub id: String,
    pub name: String,
    pub source: String,
    pub visibility: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone)]
pub struct PreparedInjectionScripts {
    scripts: Arc<[String]>,
    descriptors: Arc<[InjectionScriptDescriptor]>,
    disable_pet: bool,
}

pub struct InjectedTarget {
    websocket_url: Arc<str>,
    pump: BridgePumpHandle,
    injection_statuses: Arc<[InjectionScriptStatus]>,
}

#[derive(Debug)]
pub struct InjectionRetryFailure {
    error: anyhow::Error,
    detail: Option<String>,
    /// 只要曾成功枚举目标，就保留端点可达的证据。
    reached_debug_endpoint: bool,
}

impl InjectionRetryFailure {
    pub fn into_error(self) -> anyhow::Error {
        self.error
    }

    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    /// 本轮重试均未成功枚举目标。页面暂时缺失或桥接失败不归为端点不可达。
    pub fn debug_endpoint_unreachable(&self) -> bool {
        !self.reached_debug_endpoint
    }
}

impl std::fmt::Display for InjectionRetryFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for InjectionRetryFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.error.source()
    }
}

impl InjectedTarget {
    pub fn websocket_url(&self) -> &str {
        &self.websocket_url
    }

    pub fn injection_statuses(&self) -> Arc<[InjectionScriptStatus]> {
        self.injection_statuses.clone()
    }

    pub fn websocket_url_arc(&self) -> Arc<str> {
        self.websocket_url.clone()
    }

    /// 常驻桥接连接的消息泵是否已经结束。
    /// 结束时页面内的桥接调用再也无法送达后端，重新注入是唯一出路。
    pub fn pump_finished(&self) -> bool {
        self.pump.is_finished()
    }

    pub async fn pump_closed(&self) {
        self.pump.finished().await;
    }

    pub async fn close(self) {
        self.pump.close().await;
    }
}

pub fn prepare_injection_scripts(
    local_router_enabled: bool,
    slim_codex_pet: bool,
    hide_full_access_warning: bool,
    quota_unlock_enabled: bool,
    user_scripts: &[String],
) -> PreparedInjectionScripts {
    use InjectionScriptVisibility::{Feature, Internal};

    let mut builtin_scripts = vec![
        (
            "bridge-helpers",
            "桥接辅助",
            CODEY_BRIDGE_SCRIPT,
            r#"typeof window.__codexSessionDeleteBridge === "function"
              && typeof window.__codeyCall === "function"
              ? "桥接函数可调用" : """#
                .to_string(),
            Internal,
        ),

        (
            "model-whitelist",
            "模型白名单",
            MODEL_WHITELIST_INJECT_SCRIPT,
            r#"(() => {
              const patch = window.__codeyModelWhitelistPatch;
              if (!patch || typeof patch.delivery !== "function") return "";
              return patch.delivery()?.responsePatchInstalled === true
                ? "模型列表响应补丁已安装"
                : "";
            })()"#
                .to_string(),
            Internal,
        ),
        (
            "pet-control-shield",
            "宠物控制精简",
            PET_CONTROL_SHIELD_SCRIPT,
            format!(
                r#"window.__codeyPetControlShield?.enabled === {slim_codex_pet}
                  && typeof window.__codeyPetControlShield?.block === "function"
                  ? {} : """#,
                if slim_codex_pet {
                    serde_json::to_string("宠物控制精简已启用")
                        .expect("pet probe detail should serialize")
                } else {
                    format!(
                        "{{ effective: false, inactive: true, detail: {} }}",
                        serde_json::to_string("控制器已就绪，当前精简策略关闭")
                            .expect("pet inactive detail should serialize")
                    )
                }
            ),
            Feature,
        ),
        (
            "security-warning-shield",
            "安全提示控制",
            SECURITY_WARNING_SHIELD_SCRIPT,
            format!(
                r#"window.__codeySecurityWarningShieldInstalled === true
                  && window.__codeySecurityWarningShield?.enabled === {hide_full_access_warning}
                  && typeof window.__codeySecurityWarningShield?.dismissWarnings === "function"
                  ? {} : """#,
                if hide_full_access_warning {
                    serde_json::to_string("安全提示屏蔽已启用")
                        .expect("security probe detail should serialize")
                } else {
                    format!(
                        "{{ effective: false, inactive: true, detail: {} }}",
                        serde_json::to_string("控制器已就绪，当前屏蔽策略关闭")
                            .expect("security inactive detail should serialize")
                    )
                }
            ),
            Feature,
        ),
        (
            "settings-overlay-loader",
            "配置面板加载器",
            lazy_settings_overlay_loader_script(),
            r#"typeof window.__codeySettingsOverlay?.toggle === "function"
              ? (window.__codeySettingsOverlay.__codeyLazyLoader
                ? "配置面板按需加载器可用" : "配置面板已加载")
              : """#
                .to_string(),
            Internal,
        ),
        (
            "renderer-controls",
            "渲染器控制",
            RENDERER_INJECT_SCRIPT,
            r#"(() => {
              if (window.__codeyRendererCoreLoaded !== true
                || typeof window.__codeyRendererScan !== "function"
                || typeof window.__codeyLoadSessionTools !== "function") return "";
              // 只有接入桌面宿主的页面才登记 RPC 客户端。
              if (window.__codeyAppServerManagerHosted === true
                && !window.__codeySharedRuntime?.appServerRequestClient?.())
                return { effective: false, detail: "渲染器控制已加载，等待本机 RPC 连接" };
              const locale = window.__codeyDefaultChineseLocale?.snapshot?.();
              return locale?.locale === "zh-CN"
                ? `渲染器控制、默认中文与按需加载 API 可用（Statsig client ${locale.statsigClientsPatched} 个）`
                : "渲染器控制与按需加载 API 可用";
            })()"#
                .to_string(),
            Internal,
        ),
        (
            "prompt-optimize",
            "提示词优化",
            PROMPT_OPTIMIZE_SCRIPT,
            r#"(() => {
              const optimizer = window.__codeyPromptOptimize;
              if (!optimizer || typeof optimizer.snapshot !== "function") return "";
              const snapshot = optimizer.snapshot();
              if (snapshot.ready !== true) return "";
              return snapshot.enabled === true
                ? "提示词优化按钮已就绪"
                : { effective: false, inactive: true, detail: "提示词优化已关闭" };
            })()"#
                .to_string(),
            Feature,
        ),
        (
            "conversation-stats",
            "对话用量",
            CONVERSATION_STATS_SCRIPT,
            r#"(() => {
              const stats = window.__codeyConversationStats;
              if (stats?.installed !== true || typeof stats.snapshot !== "function") return "";
              const snapshot = stats.snapshot();
              if (snapshot.anchorFound !== true) {
                return { effective: false, inactive: true, detail: "等待输入栏" };
              }
              if (!snapshot.sessionId) {
                return { effective: false, inactive: true, detail: "等待对话建立" };
              }
              return snapshot.mounted === true && snapshot.subscribed === true
                ? "对话用量统计条已就绪"
                : { effective: false, detail: "尚未订阅对话用量" };
            })()"#
                .to_string(),
            Feature,
        ),
    ];
    if quota_unlock_enabled {
        builtin_scripts.push((
            "quota-unlock",
            "额度用尽后仍可发送",
            QUOTA_UNLOCK_SCRIPT,
            r#"(() => {
              const status = window.__codeyQuotaUnlock?.status?.();
              if (!status) return "";
              return status.enabled === true
                ? { effective: true, detail: `额度状态兼容已处理 ${status.sanitized ?? 0} 次` }
                : { effective: false, inactive: true, detail: "额度状态兼容已关闭" };
            })()"#
                .to_string(),
            Feature,
        ));
    }
    let mut core_bundle = String::with_capacity(
        CODEY_BRIDGE_SCRIPT.len()
            + MODEL_WHITELIST_INJECT_SCRIPT.len()
            + RENDERER_INJECT_SCRIPT.len()
            + PET_CONTROL_SHIELD_SCRIPT.len()
            + SECURITY_WARNING_SHIELD_SCRIPT.len()
            + PROMPT_OPTIMIZE_SCRIPT.len()
            + CONVERSATION_STATS_SCRIPT.len()
            + QUOTA_UNLOCK_SCRIPT.len()
            + 4096,
    );
    let mut descriptors = Vec::with_capacity(builtin_scripts.len() + user_scripts.len());
    for (id, name, script, probe, visibility) in builtin_scripts {
        let descriptor = InjectionScriptDescriptor {
            id: id.to_string(),
            name: name.to_string(),
            source: "builtin",
            visibility,
            probe: Some(probe),
        };
        let prepared = if id == "model-whitelist" {
            Cow::Owned(format!(
                "window.__codeyNativeModelSelectionOnly = {};\n{script}",
                !local_router_enabled,
            ))
        } else {
            prepare_script(script, slim_codex_pet)
        };
        append_guarded_script(&mut core_bundle, &descriptor, prepared.as_ref());
        descriptors.push(descriptor);
    }

    let mut scripts = Vec::with_capacity(1 + user_scripts.len());
    scripts.push(core_bundle);
    for (index, script) in user_scripts
        .iter()
        .filter(|script| !script.trim().is_empty())
        .enumerate()
    {
        let descriptor = InjectionScriptDescriptor {
            id: format!("user-script-{}", index + 1),
            name: format!("用户脚本 {}", index + 1),
            source: "user",
            visibility: Feature,
            probe: None,
        };
        let mut guarded = String::with_capacity(script.len() + 512);
        append_guarded_script(&mut guarded, &descriptor, script);
        scripts.push(guarded);
        descriptors.push(descriptor);
    }
    PreparedInjectionScripts {
        scripts: Arc::from(scripts),
        descriptors: Arc::from(descriptors),
        disable_pet: slim_codex_pet,
    }
}

fn prepare_script(script: &str, slim_codex_pet: bool) -> Cow<'_, str> {
    if !script.contains("__CODEY_SLIM_PET__") {
        return Cow::Borrowed(script);
    }
    Cow::Owned(script.replace(
        "__CODEY_SLIM_PET__",
        if slim_codex_pet { "true" } else { "false" },
    ))
}

fn append_guarded_script(
    bundle: &mut String,
    descriptor: &InjectionScriptDescriptor,
    script: &str,
) {
    let id = serde_json::to_string(&descriptor.id).expect("script id should serialize");
    let name = serde_json::to_string(&descriptor.name).expect("script name should serialize");
    let source = serde_json::to_string(descriptor.source).expect("script source should serialize");
    // Built-ins repair their own state on reconnect; user scripts may install
    // listeners or timers and should run only once per document after success.
    if descriptor.source == "user" {
        bundle.push_str("\nif (window.__codeyInjectionStatus?.[");
        bundle.push_str(&id);
        bundle.push_str("]?.status !== \"executed\") {\n");
    }
    bundle.push_str("\n(window.__codeyInjectionStatus ||= Object.create(null))[");
    bundle.push_str(&id);
    bundle.push_str("] = { id: ");
    bundle.push_str(&id);
    bundle.push_str(", name: ");
    bundle.push_str(&name);
    bundle.push_str(", source: ");
    bundle.push_str(&source);
    bundle.push_str(", status: \"pending\", detail: null, error: null };\n");
    bundle.push_str("try {\n");
    bundle.push_str(script);
    bundle.push_str("\n  const completedEntry = window.__codeyInjectionStatus[");
    bundle.push_str(&id);
    bundle.push_str("];\n");
    bundle.push_str(
        "  if (completedEntry.status === \"pending\") completedEntry.status = \"executed\";\n",
    );
    bundle.push_str("} catch (error) {\n");
    bundle.push_str(
        "  const message = error instanceof Error\n    ? `${error.name}: ${error.message}${error.stack ? `\\n${error.stack}` : \"\"}`\n    : String(error || \"未知错误\");\n",
    );
    bundle.push_str("  const registry = window.__codeyInjectionStatus ||= Object.create(null);\n");
    bundle.push_str("  const entry = registry[");
    bundle.push_str(&id);
    bundle.push_str("] ||= { id: ");
    bundle.push_str(&id);
    bundle.push_str(", name: ");
    bundle.push_str(&name);
    bundle.push_str(", source: ");
    bundle.push_str(&source);
    bundle.push_str(" };\n");
    bundle.push_str("  entry.status = \"failed\";\n");
    bundle.push_str("  entry.error = message.slice(0, ");
    bundle.push_str(&MAX_INJECTION_ERROR_CHARS.to_string());
    bundle.push_str(");\n  console.error(\"[Codey] ");
    bundle.push_str(&descriptor.name);
    bundle.push_str(" injection failed\", error);\n}\n");
    if descriptor.source == "user" {
        bundle.push_str("}\n");
    }
}

pub fn spawn_injectable_target_prefetch(debug_port: u16) -> crate::target_prefetch::PrefetchTask {
    crate::target_prefetch::spawn_target_prefetch(debug_port, CDP_INJECTION_TIMEOUT)
}

pub async fn retry_inject_with_scripts(
    debug_port: u16,
    handler: BridgeHandler,
    scripts: &PreparedInjectionScripts,
) -> std::result::Result<InjectedTarget, InjectionRetryFailure> {
    retry_inject_with_prefetched_target(debug_port, handler, scripts, None).await
}

pub async fn retry_inject_with_prefetched_target(
    debug_port: u16,
    handler: BridgeHandler,
    scripts: &PreparedInjectionScripts,
    prefetched_target: Option<crate::target_prefetch::PrefetchTask>,
) -> std::result::Result<InjectedTarget, InjectionRetryFailure> {
    // Renderer asset preparation on newer Windows Codex builds can consume
    // more than ten seconds before the first injectable page appears. Keep
    // enough budget for the bridge commands after discovery while retaining a
    // hard startup deadline.
    let started = tokio::time::Instant::now();
    let deadline = started + CDP_INJECTION_TIMEOUT;
    let mut stats = InjectionRetryStats::default();
    // 先限时交接预取，给常规枚举、桥接安装与确认留下预算。
    let mut prefetched_target = match prefetched_target {
        Some(prefetch) => {
            let (target, diagnostics) = prefetch
                .wait(prefetch_handoff_deadline(started, deadline))
                .await;
            stats.prefetch = Some(diagnostics);
            target
        }
        None => None,
    };
    let mut delay = Duration::from_millis(100);
    let phase = Arc::new(AtomicU8::new(InjectionPhase::DiscoverTargets as u8));
    let mut previous_error = stats
        .prefetch
        .as_ref()
        .and_then(|prefetch| prefetch.last_discovery_error.clone());
    let mut retained_bridge = None;
    let (last_error, detail) = loop {
        stats.attempts += 1;
        let attempt_started = tokio::time::Instant::now();
        match tokio::time::timeout_at(
            deadline,
            run_injection_attempt(
                retained_bridge.take(),
                prefetched_target.take(),
                debug_port,
                handler.clone(),
                scripts,
                &phase,
                deadline,
            ),
        )
        .await
        {
            Ok(AttemptOutcome::Injected { target, readiness }) => {
                stats.readiness = Some(readiness);
                stats.report("injected", started.elapsed(), None);
                return Ok(target);
            }
            Ok(AttemptOutcome::Retry { error, retained }) => {
                retained_bridge = retained;
                let current_phase = InjectionPhase::from_raw(phase.load(Ordering::Acquire));
                stats.record_failure(current_phase, attempt_started.elapsed());
                let detail = injection_failure_detail(&error);
                let retry_budget = if matches!(current_phase, InjectionPhase::VerifyReadiness) {
                    delay + MINIMUM_VERIFICATION_BUDGET
                } else {
                    delay
                };
                if tokio::time::Instant::now() + retry_budget > deadline {
                    if let Some(bridge) = retained_bridge
                        .take()
                        .filter(|bridge| !bridge.pump.is_finished())
                    {
                        stats.report("acceptedUnverified", started.elapsed(), Some(&detail));
                        return Ok(bridge.into_injected(
                            scripts.statuses_with_error("启动确认未完成，等待后台复核注入状态"),
                        ));
                    }
                    stats.report("noRetryBudget", started.elapsed(), Some(&detail));
                    break (
                        anyhow::anyhow!(
                            "Codex CDP bridge 注入失败（阶段：{}；{}）",
                            current_phase.label(),
                            safe_injection_error_summary(&error)
                        ),
                        detail,
                    );
                }
                previous_error = Some(safe_injection_error_summary(&error));
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            Err(_) => {
                let current_phase = InjectionPhase::from_raw(phase.load(Ordering::Acquire));
                stats.record_failure(current_phase, attempt_started.elapsed());
                let detail = injection_deadline_detail(
                    current_phase,
                    started.elapsed(),
                    attempt_started.elapsed(),
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                );
                stats.report("deadlineExceeded", started.elapsed(), Some(&detail));
                let previous_error = previous_error
                    .as_deref()
                    .map(|error| format!("；最近一次失败：{error}"))
                    .unwrap_or_default();
                break (
                    anyhow::anyhow!(
                        "等待 Codex CDP bridge 注入超时（{} ms，阶段：{}{}）",
                        CDP_INJECTION_TIMEOUT.as_millis(),
                        current_phase.label(),
                        previous_error
                    ),
                    detail,
                );
            }
        }
    };
    Err(stats.into_failure(last_error, detail))
}

fn prefetch_handoff_deadline(
    started: tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> tokio::time::Instant {
    let remaining = deadline.saturating_duration_since(started);
    started + PREFETCH_HANDOFF_BUDGET.min(remaining.saturating_sub(MINIMUM_VERIFICATION_BUDGET))
}

#[derive(Default)]
struct InjectionRetryStats {
    prefetch: Option<crate::target_prefetch::PrefetchDiagnostics>,
    readiness: Option<serde_json::Value>,
    attempts: u32,
    phase_failures: [u32; INJECTION_PHASES.len()],
    failure_expense_ms: u64,
    last_failure_phase: Option<InjectionPhase>,
}

impl InjectionRetryStats {
    fn record_failure(&mut self, phase: InjectionPhase, cost: Duration) {
        self.phase_failures[phase as usize] += 1;
        self.failure_expense_ms += cost.as_millis() as u64;
        self.last_failure_phase = Some(phase);
    }

    fn into_failure(self, error: anyhow::Error, detail: String) -> InjectionRetryFailure {
        // 进入目标选择就说明枚举已成功；之后再次枚举失败也不能抹去该证据。
        let reached_debug_endpoint = self.phase_failures[InjectionPhase::SelectTarget as usize..]
            .iter()
            .any(|count| *count > 0)
            || self
                .prefetch
                .as_ref()
                .is_some_and(|prefetch| prefetch.reached_debug_endpoint);
        InjectionRetryFailure {
            error,
            detail: Some(detail),
            reached_debug_endpoint,
        }
    }

    fn bridge_failures(&self) -> u32 {
        self.phase_failures[InjectionPhase::InstallBridge as usize..]
            .iter()
            .sum()
    }

    fn report(&self, outcome: &str, elapsed: Duration, last_error: Option<&str>) {
        let failures: serde_json::Map<String, serde_json::Value> = INJECTION_PHASES
            .iter()
            .filter(|phase| self.phase_failures[**phase as usize] > 0)
            .map(|phase| {
                (
                    phase.key().to_string(),
                    serde_json::json!(self.phase_failures[*phase as usize]),
                )
            })
            .collect();
        let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
            "cdp.injection_retry_summary",
            serde_json::json!({
                "outcome": outcome,
                "prefetch": self.prefetch,
                "readiness": self.readiness,
                "attempts": self.attempts,
                "discoveryFailures": self.phase_failures[..=InjectionPhase::SelectTarget as usize].iter().sum::<u32>(),
                "bridgeFailures": self.bridge_failures(),
                "failures": failures,
                "failureExpenseMs": self.failure_expense_ms,
                "lastFailurePhase": self.last_failure_phase.map(InjectionPhase::key),
                "lastError": last_error,
                "totalMs": elapsed.as_millis() as u64,
            }),
        );
    }
}

fn injection_failure_detail(error: &anyhow::Error) -> String {
    truncate_chars(&format!("{error:#}"), MAX_INJECTION_DETAIL_CHARS)
}

fn injection_deadline_detail(
    phase: InjectionPhase,
    total: Duration,
    attempt: Duration,
    remaining: Duration,
) -> String {
    format!(
        "injection deadline exceeded: phase={}; totalMs={}; attemptMs={}; remainingMs={}",
        phase.key(),
        total.as_millis(),
        attempt.as_millis(),
        remaining.as_millis(),
    )
}

fn summarize_cdp_targets(targets: &[CdpTarget]) -> String {
    if targets.is_empty() {
        return "[]".to_string();
    }
    let visible = targets
        .iter()
        .take(6)
        .map(|target| {
            format!(
                "{{type:{},url:{:?},ws:{}}}",
                truncate_chars(&target.target_type, 20),
                safe_target_url_shape(&target.url),
                target.web_socket_debugger_url.is_some()
            )
        })
        .collect::<Vec<_>>();
    let omitted = targets.len().saturating_sub(visible.len());
    if omitted == 0 {
        format!("[{}]", visible.join(","))
    } else {
        format!("[{},+{omitted}]", visible.join(","))
    }
}

fn safe_target_url_shape(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.to_ascii_lowercase().starts_with("app://") {
        let end = trimmed
            .char_indices()
            .find_map(|(index, character)| matches!(character, '?' | '#').then_some(index))
            .unwrap_or(trimmed.len());
        return truncate_chars(&trimmed[..end], 100);
    }
    trimmed
        .split_once(':')
        .filter(|(scheme, _)| {
            !scheme.is_empty()
                && scheme.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
                })
        })
        .map(|(scheme, _)| format!("{}:", scheme.to_ascii_lowercase()))
        .unwrap_or_else(|| "<unknown>".to_string())
}

fn safe_injection_error_summary(error: &anyhow::Error) -> String {
    let message = format!("{error:#}");
    if let Some((_, targets)) = message.split_once("CDP targets=") {
        let targets = targets
            .split_once(']')
            .map(|(targets, _)| format!("{targets}]"))
            .unwrap_or_else(|| "[]".to_string());
        return truncate_chars(
            &format!("未发现匹配的 Codex renderer；CDP targets={targets}"),
            MAX_INJECTION_ERROR_CHARS,
        );
    }
    let normalized = message.to_ascii_lowercase();
    if normalized.contains("failed to query cdp targets")
        || normalized.contains("枚举 codex cdp 页面失败")
    {
        "CDP 页面列表尚不可用".to_string()
    } else if normalized.contains("timed out connecting cdp websocket")
        || normalized.contains("failed to connect")
    {
        "CDP WebSocket 连接失败".to_string()
    } else if normalized.contains("timed out waiting for cdp command") {
        "CDP 命令未在单次响应预算内完成".to_string()
    } else if normalized.contains("codey 内嵌配置面板注入失败") {
        "Codey 浮层未就绪".to_string()
    } else if normalized.contains("codex 辅助窗口") {
        "注入目标是 Codex 辅助窗口，已改选主窗口".to_string()
    } else if normalized.contains("空白文档缺少持久新文档脚本") {
        "空白文档缺少持久新文档脚本，需重新安装桥接".to_string()
    } else if normalized.contains("尚未完成首次导航") {
        "Codex 页面尚未完成首次导航".to_string()
    } else {
        "内部注入尝试失败".to_string()
    }
}

struct EstablishedInjection {
    target_id: String,
    websocket_url: Arc<str>,
    pump: BridgePumpHandle,
    /// 装桥会话上顺带执行的就绪探针结果，只供首轮确认使用。
    install_probe: Option<serde_json::Value>,
}

impl EstablishedInjection {
    fn into_injected(self, injection_statuses: Arc<[InjectionScriptStatus]>) -> InjectedTarget {
        crate::renderer_asset_patch::mark_main_page(&self.target_id);
        let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
            "cdp.renderer_asset_patch_summary",
            serde_json::json!({ "targetId": self.target_id,
                "patchSession": crate::renderer_asset_patch::page_stats(&self.target_id) }),
        );
        InjectedTarget {
            websocket_url: self.websocket_url,
            pump: self.pump,
            injection_statuses,
        }
    }
}

/// 确认阶段的失败需要区分恢复方式：页面暂时无法应答或仍在首次导航时只要保留
/// 桥接继续确认；注入脚本缺失、装到辅助窗口或 CDP 连接失效时才需要整轮重装。
#[derive(Debug)]
struct VerifyFailure {
    reinstall: bool,
    error: anyhow::Error,
}

impl VerifyFailure {
    fn retain(error: anyhow::Error) -> Self {
        Self {
            reinstall: false,
            error,
        }
    }

    fn reinstall(error: anyhow::Error) -> Self {
        Self {
            reinstall: true,
            error,
        }
    }
}

/// 装桥后的就绪探针：同步读取，不等待页面里的任何 Promise。
const READINESS_PROBE_SCRIPT: &str = r#"JSON.stringify({
  href: String(location.href),
  bridge: typeof window.__codexSessionDeleteBridge === "function",
  overlay: typeof window.__codeySettingsOverlay?.toggle === "function",
  modelPatch: typeof window.__codeyModelWhitelistPatch?.apply === "function",
  overlayError: String(window.__codeyOverlayError || "").slice(0, 300),
})"#;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ReadinessProbe {
    href: String,
    bridge: bool,
    overlay: bool,
    model_patch: bool,
    overlay_error: String,
}

impl ReadinessProbe {
    fn from_response(response: &serde_json::Value) -> Result<Self> {
        let payload = runtime_value(response)
            .and_then(serde_json::Value::as_str)
            .context("就绪探针未返回可解析结果")?;
        serde_json::from_str(payload).context("解析就绪探针结果失败")
    }

    fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "url": safe_target_url_shape(&self.href),
            "modelPatch": self.model_patch,
        })
    }
}

/// 辅助窗口与脚本缺失需要重装。空白页已注册文档脚本时可以等待首次导航。
fn judge_readiness(
    probe: ReadinessProbe,
    persistent_scripts_registered: bool,
) -> std::result::Result<ReadinessProbe, VerifyFailure> {
    if codey_runtime_core::cdp::is_auxiliary_codex_window_url(&probe.href) {
        return Err(VerifyFailure::reinstall(anyhow::anyhow!(
            "注入目标是 Codex 辅助窗口（{}），需要重新选择主窗口",
            safe_target_url_shape(&probe.href)
        )));
    }
    let href = probe.href.trim();
    if href.is_empty() || href.eq_ignore_ascii_case("about:blank") {
        if !persistent_scripts_registered {
            return Err(VerifyFailure::reinstall(anyhow::anyhow!(
                "空白文档缺少持久新文档脚本，需重新安装桥接"
            )));
        }
        return Err(VerifyFailure::retain(anyhow::anyhow!(
            "Codex 页面尚未完成首次导航"
        )));
    }
    if !(probe.bridge && probe.overlay) {
        let message = if probe.overlay_error.is_empty() {
            "未生成浮层控制器"
        } else {
            probe.overlay_error.as_str()
        };
        // 浮层由加载器脚本同步生成，缺失说明注入脚本没在当前文档执行，只能重装。
        return Err(VerifyFailure::reinstall(anyhow::anyhow!(
            "Codey 内嵌配置面板注入失败：{message}"
        )));
    }
    Ok(probe)
}

enum AttemptOutcome {
    Injected {
        target: InjectedTarget,
        readiness: serde_json::Value,
    },
    Retry {
        error: anyhow::Error,
        retained: Option<EstablishedInjection>,
    },
}

async fn run_injection_attempt(
    retained: Option<EstablishedInjection>,
    prefetched_target: Option<CdpTarget>,
    debug_port: u16,
    handler: BridgeHandler,
    scripts: &PreparedInjectionScripts,
    phase: &AtomicU8,
    deadline: tokio::time::Instant,
) -> AttemptOutcome {
    let mut bridge = match retained.filter(|bridge| !bridge.pump.is_finished()) {
        Some(bridge) => bridge,
        // 没有可复用的桥接（首轮，或上一轮留下的桥接泵已随页面导航/目标关闭
        // 而结束）时回到发现阶段整轮重建。
        None => {
            match establish_injection(debug_port, prefetched_target, handler, scripts, phase).await
            {
                Ok(bridge) => bridge,
                Err(error) => {
                    return AttemptOutcome::Retry {
                        error,
                        retained: None,
                    };
                }
            }
        }
    };
    match verify_injection(&mut bridge, phase, deadline).await {
        Ok(probe) => {
            phase.store(InjectionPhase::ReadStatuses as u8, Ordering::Release);
            // 状态探测只用于诊断，不进启动关键路径：桥接与浮层已证明注入可用，
            // 真实状态由界面请求时的 refresh_injection_statuses 补齐。
            AttemptOutcome::Injected {
                target: bridge.into_injected(scripts.statuses_with_error("启动后复核注入状态")),
                readiness: probe.summary(),
            }
        }
        Err(failure)
            if failure.reinstall
                || bridge.pump.is_finished()
                || target_health_error_requires_rediscovery(&failure.error)
                || format!("{:#}", failure.error)
                    .contains("CDP websocket closed before response") =>
        {
            // 确认端明确要求重建：显式关掉这条会话（其文档脚本随会话注销），
            // 下一轮从头装桥。
            if deadline.saturating_duration_since(tokio::time::Instant::now())
                >= BRIDGE_CLOSE_RESERVED
            {
                bridge.pump.close().await;
            } else {
                // 临近整轮截止时直接释放泵，避免关闭握手吞掉已取得的确认错误。
                drop(bridge.pump);
            }
            AttemptOutcome::Retry {
                error: failure.error,
                retained: None,
            }
        }
        Err(failure) => AttemptOutcome::Retry {
            error: failure.error,
            retained: Some(bridge),
        },
    }
}

async fn establish_injection(
    debug_port: u16,
    prefetched_target: Option<CdpTarget>,
    handler: BridgeHandler,
    scripts: &PreparedInjectionScripts,
    phase: &AtomicU8,
) -> Result<EstablishedInjection> {
    // 补丁服务通常在 Codex 启动前已拉起；看门狗重注入或 Codex 自行重启后
    // 由这里补上。服务独立于桥接，失败不阻断注入。
    crate::renderer_asset_patch::ensure_service(debug_port, scripts.disable_pet);
    phase.store(InjectionPhase::DiscoverTargets as u8, Ordering::Release);
    // 握手窗口内已锁定目标：两个发现阶段视作已过，直接建连。
    let target = match prefetched_target {
        Some(target) => {
            phase.store(InjectionPhase::SelectTarget as u8, Ordering::Release);
            target
        }
        None => {
            let targets = list_targets(debug_port)
                .await
                .context("枚举 Codex CDP 页面失败")?;
            phase.store(InjectionPhase::SelectTarget as u8, Ordering::Release);
            pick_injectable_codex_page_target(&targets).with_context(|| {
                format!(
                    "没有找到可注入的 Codex renderer；CDP targets={}",
                    summarize_cdp_targets(&targets)
                )
            })?
        }
    };
    let websocket_url: Arc<str> = Arc::from(
        target
            .web_socket_debugger_url
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("Codex 页面没有 CDP WebSocket 地址"))?,
    );
    let handler = with_lazy_loaders(handler, websocket_url.clone());
    phase.store(InjectionPhase::InstallBridge as u8, Ordering::Release);
    let (pump, install_probe) = install_bridge_with_options(
        &websocket_url,
        codey_runtime_core::bridge::BRIDGE_BINDING_NAME,
        handler,
        &scripts.scripts,
        BridgeInstallOptions {
            readiness_probe: Some(READINESS_PROBE_SCRIPT),
        },
    )
    .await
    .with_context(|| format!("向 Codex renderer {} 安装 CDP bridge 失败", target.id))?;
    Ok(EstablishedInjection {
        target_id: target.id,
        websocket_url,
        pump,
        install_probe,
    })
}

/// 启动确认桥接与浮层在当前文档可用，且页面是主窗口。
async fn verify_injection(
    bridge: &mut EstablishedInjection,
    phase: &AtomicU8,
    deadline: tokio::time::Instant,
) -> std::result::Result<ReadinessProbe, VerifyFailure> {
    phase.store(InjectionPhase::VerifyReadiness as u8, Ordering::Release);
    let response = match bridge.install_probe.take() {
        Some(response) => response,
        None => probe_readiness(&bridge.websocket_url, deadline)
            .await
            .map_err(|error| VerifyFailure::retain(error.context("确认页面注入就绪失败")))?,
    };
    let probe = ReadinessProbe::from_response(&response).map_err(VerifyFailure::retain)?;
    judge_readiness(probe, bridge.pump.persistent_scripts_registered())
}

/// 独立连接上的就绪探针，预算受整轮截止时间约束。超时说明页面忙或仍在
/// 导航，调用方保留桥接稍后重探，不会因此重装。
async fn probe_readiness(
    websocket_url: &str,
    deadline: tokio::time::Instant,
) -> Result<serde_json::Value> {
    let budget = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .saturating_sub(INJECTION_FINISH_MARGIN)
        .min(READINESS_PROBE_TIMEOUT);
    anyhow::ensure!(
        budget >= READINESS_PROBE_MIN_BUDGET,
        "剩余注入预算不足以完成就绪确认（remainingMs={}）",
        budget.as_millis()
    );
    tokio::time::timeout(
        budget,
        codey_runtime_core::bridge::evaluate_script_with_await_promise_timeout(
            websocket_url,
            READINESS_PROBE_SCRIPT,
            false,
            budget,
        ),
    )
    .await
    .map_err(anyhow::Error::from)
    .and_then(|response| response)
}

impl PreparedInjectionScripts {
    pub fn statuses_with_error(&self, error: impl Into<String>) -> Arc<[InjectionScriptStatus]> {
        let error: String = error.into();
        let error = truncate_chars(&error, MAX_INJECTION_ERROR_CHARS);
        Arc::from(
            self.descriptors
                .iter()
                .map(|descriptor| InjectionScriptStatus {
                    id: descriptor.id.clone(),
                    name: descriptor.name.clone(),
                    source: descriptor.source.to_string(),
                    visibility: descriptor.visibility.as_str().to_string(),
                    status: "unknown".to_string(),
                    detail: None,
                    error: Some(error.clone()),
                })
                .collect::<Vec<_>>(),
        )
    }
}

#[derive(Deserialize)]
struct RuntimeInjectionStatus {
    id: String,
    status: String,
    detail: Option<String>,
    error: Option<String>,
}

pub async fn read_injection_statuses(
    websocket_url: &str,
    scripts: &PreparedInjectionScripts,
) -> Result<Arc<[InjectionScriptStatus]>> {
    let result: Result<Arc<[InjectionScriptStatus]>> = async {
        let response = codey_runtime_core::bridge::evaluate_script_with_await_promise(
            websocket_url,
            &injection_status_snapshot_script(&scripts.descriptors),
            true,
        )
        .await
        .context("查询脚本注入状态失败")?;
        let payload = runtime_value(&response)
            .and_then(serde_json::Value::as_str)
            .context("脚本注入状态未返回可解析结果")?;
        let reported = serde_json::from_str::<Vec<RuntimeInjectionStatus>>(payload)
            .context("解析脚本注入状态失败")?;
        Ok(reconcile_injection_statuses(&scripts.descriptors, reported))
    }
    .await;

    match result {
        Ok(statuses) => {
            record_failed_injection_statuses(websocket_url, &statuses).await;
            Ok(statuses)
        }
        Err(error) => {
            error_log::record_failure_async(
                "injection_status_failed",
                "read_injection_statuses",
                format!("{error:#}"),
                serde_json::json!({
                    "websocketUrl": websocket_url,
                }),
            )
            .await;
            Err(error)
        }
    }
}

async fn record_failed_injection_statuses(websocket_url: &str, statuses: &[InjectionScriptStatus]) {
    for status in statuses
        .iter()
        .filter(|status| status.status == "failed" || status.error.is_some())
    {
        error_log::record_failure_async(
            "injection_script_failed",
            status.id.clone(),
            status
                .error
                .clone()
                .unwrap_or_else(|| "注入脚本报告执行失败".to_string()),
            serde_json::json!({
                "name": status.name.as_str(),
                "source": status.source.as_str(),
                "detail": status.detail.as_deref(),
                "websocketUrl": websocket_url,
            }),
        )
        .await;
    }
}

#[derive(Debug)]
pub struct ModelWhitelistRefresh {
    /// The response patch is installed, so the next native `model/list`
    /// fetch will carry Fast and thinking-strength repairs. The live picker
    /// is not rewritten in place.
    pub deferred: bool,
}

pub async fn refresh_model_whitelist(
    websocket_url: &str,
    expected_catalog: &serde_json::Value,
) -> Result<ModelWhitelistRefresh> {
    let response = codey_runtime_core::bridge::evaluate_script_with_await_promise(
        websocket_url,
        &model_whitelist_refresh_script(expected_catalog),
        true,
    )
    .await
    .context("请求 Codex 刷新模型列表失败")?;
    verify_model_whitelist_refresh_response(&response)
}

fn model_whitelist_refresh_script(expected_catalog: &serde_json::Value) -> String {
    let expected_catalog =
        serde_json::to_string(expected_catalog).expect("model catalog should serialize");
    format!(
        r#"(async () => {{
  const expectedCatalog = {expected_catalog};
  const expectedModels = Array.isArray(expectedCatalog.models)
    ? expectedCatalog.models
    : [];
  const expectedDefaultModel = typeof expectedCatalog.default_model === "string"
    ? expectedCatalog.default_model
    : typeof expectedCatalog.model === "string"
      ? expectedCatalog.model
      : "";
  const matchesExpected = (snapshot) => (
    snapshot?.loaded === true
    && Array.isArray(snapshot.models)
    && snapshot.models.length === expectedModels.length
    && snapshot.models.every((model, index) => model === expectedModels[index])
    && snapshot.defaultModel === expectedDefaultModel
  );
  // The inject patch only rewrites native `model/list` responses. Saving a
  // catalog therefore cannot patch an already mounted picker in place; the
  // next fetch applies Fast and thinking-strength repairs. That is a
  // deferred delivery, not a failure. Only a missing response patch is.
  const catalogAccepted = (delivery) => (
    delivery?.responsePatchInstalled === true
    && delivery?.pendingQueryEntries === 0
  );
  const deliverySummary = (delivery) => delivery
    ? `（responsePatchInstalled=${{Boolean(delivery.responsePatchInstalled)}}, pendingQueryEntries=${{delivery.pendingQueryEntries}}）`
    : "";
  let snapshot = null;
  let delivery = null;
  let lastError = "模型白名单补丁尚未就绪";
  for (const delay of [0, 80, 200, 500, 1000, 2000]) {{
    if (delay > 0) {{
      await new Promise((resolve) => window.setTimeout(resolve, delay));
    }}
    const patch = window.__codeyModelWhitelistPatch;
    if (
      !patch
      || typeof patch.setCatalog !== "function"
      || typeof patch.delivery !== "function"
      || typeof patch.snapshot !== "function"
    ) {{
      lastError = "模型白名单补丁尚未就绪";
      continue;
    }}
    try {{
      const updated = await patch.setCatalog(expectedCatalog);
      snapshot = patch.snapshot();
      delivery = patch.delivery();
      if (updated !== true) {{
        lastError = "模型白名单拒绝了后端推送的目录";
      }} else if (!matchesExpected(snapshot)) {{
        lastError = "模型白名单快照与已保存配置不一致";
      }} else if (catalogAccepted(delivery)) {{
        return JSON.stringify({{ ok: true, delivered: "deferred", snapshot, delivery }});
      }} else {{
        lastError = delivery?.responsePatchInstalled === true
          ? "模型查询缓存尚未更新"
          : "模型响应补丁未安装";
      }}
    }} catch (error) {{
      lastError = error instanceof Error ? error.message : String(error);
    }}
  }}
  return JSON.stringify({{ ok: false, error: `${{lastError}}${{deliverySummary(delivery)}}`, snapshot, delivery }});
}})()"#
    )
}

fn verify_model_whitelist_refresh_response(
    response: &serde_json::Value,
) -> Result<ModelWhitelistRefresh> {
    let payload = runtime_value(response)
        .and_then(serde_json::Value::as_str)
        .context("Codex 模型列表热更新未返回可解析结果")?;
    let report = serde_json::from_str::<serde_json::Value>(payload)
        .context("解析 Codex 模型列表热更新结果失败")?;
    if report.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        return Ok(ModelWhitelistRefresh {
            deferred: report.get("delivered").and_then(serde_json::Value::as_str)
                == Some("deferred"),
        });
    }
    let error = report
        .get("error")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("模型白名单刷新结果未通过校验");
    anyhow::bail!("Codex 模型列表热更新失败：{error}")
}

fn injection_status_snapshot_script(descriptors: &[InjectionScriptDescriptor]) -> String {
    let mut probes = String::from("{\n");
    for descriptor in descriptors {
        let Some(probe) = descriptor.probe.as_deref() else {
            continue;
        };
        probes.push_str(&serde_json::to_string(&descriptor.id).expect("probe id should serialize"));
        probes.push_str(": () => (");
        probes.push_str(probe);
        probes.push_str("),\n");
    }
    probes.push('}');
    format!(
        r#"(async () => {{
  const registry = window.__codeyInjectionStatus || Object.create(null);
  const probes = {probes};
  const verify = async () => {{
    for (const [id, probe] of Object.entries(probes)) {{
      const entry = registry[id];
      if (!entry || !["executed", "effective", "inactive"].includes(entry.status)) continue;
      try {{
        const evidence = await probe();
        const structured = evidence && typeof evidence === "object"
          && Object.prototype.hasOwnProperty.call(evidence, "effective");
        const effective = structured ? evidence.effective === true : Boolean(evidence);
        const inactive = structured && evidence.inactive === true;
        const detail = structured ? evidence.detail : evidence;
        if (effective) {{
          entry.status = "effective";
        }} else if (inactive) {{
          entry.status = "inactive";
        }} else if (structured) {{
          entry.status = "executed";
        }}
        if (detail) entry.detail = String(detail);
      }} catch (error) {{
        entry.status = "failed";
        entry.error = String(error instanceof Error
          ? `${{error.name}}: ${{error.message}}`
          : error || "生效自检失败").slice(0, {MAX_INJECTION_ERROR_CHARS});
      }}
    }}
  }};
  const hasPendingProbe = () => Object.keys(probes)
    .some((id) => registry[id]?.status === "executed");
  await verify();
  for (const delay of [50, 200, 750]) {{
    if (!hasPendingProbe()) break;
    await new Promise((resolve) => setTimeout(resolve, delay));
    await verify();
  }}
  return JSON.stringify(Object.values(registry));
}})()"#
    )
}

fn reconcile_injection_statuses(
    descriptors: &[InjectionScriptDescriptor],
    reported: Vec<RuntimeInjectionStatus>,
) -> Arc<[InjectionScriptStatus]> {
    let mut reported = reported
        .into_iter()
        .map(|status| (status.id.clone(), status))
        .collect::<HashMap<_, _>>();
    Arc::from(
        descriptors
            .iter()
            .map(|descriptor| {
                let Some(status) = reported.remove(&descriptor.id) else {
                    return InjectionScriptStatus {
                        id: descriptor.id.clone(),
                        name: descriptor.name.clone(),
                        source: descriptor.source.to_string(),
                        visibility: descriptor.visibility.as_str().to_string(),
                        status: "unknown".to_string(),
                        detail: None,
                        error: Some("脚本未返回注入状态".to_string()),
                    };
                };
                let RuntimeInjectionStatus {
                    id: _,
                    status: reported_status,
                    detail,
                    error,
                } = status;
                let valid_status = matches!(
                    reported_status.as_str(),
                    "effective" | "executed" | "inactive" | "failed"
                );
                let normalized_detail = if valid_status {
                    detail
                        .map(|detail| truncate_chars(&detail, MAX_INJECTION_ERROR_CHARS))
                        .or_else(|| {
                            (reported_status == "executed").then(|| {
                                if descriptor.source == "user" {
                                    "脚本已执行，但未提供生效自检".to_string()
                                } else {
                                    "脚本已执行，但生效探针尚未通过".to_string()
                                }
                            })
                        })
                } else {
                    None
                };
                InjectionScriptStatus {
                    id: descriptor.id.clone(),
                    name: descriptor.name.clone(),
                    source: descriptor.source.to_string(),
                    visibility: descriptor.visibility.as_str().to_string(),
                    status: if valid_status {
                        reported_status
                    } else {
                        "unknown".to_string()
                    },
                    detail: normalized_detail,
                    error: if valid_status {
                        error.map(|error| truncate_chars(&error, MAX_INJECTION_ERROR_CHARS))
                    } else {
                        Some("脚本返回了未知注入状态".to_string())
                    },
                }
            })
            .collect::<Vec<_>>(),
    )
}

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn with_lazy_loaders(handler: BridgeHandler, websocket_url: Arc<str>) -> BridgeHandler {
    Arc::new(move |path, payload| {
        if path == SETTINGS_OVERLAY_LOAD_PATH {
            let websocket_url = websocket_url.clone();
            return Box::pin(async move {
                let settings_overlay_load_script = prepared_settings_overlay_load_script();
                let response = codey_runtime_core::bridge::evaluate_script(
                    &websocket_url,
                    &settings_overlay_load_script,
                )
                .await
                .context("按需加载 Codey 内嵌配置面板失败")?;
                let message = runtime_value(&response)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("配置面板加载脚本未返回状态");
                if !message.is_empty() {
                    anyhow::bail!("Codey 内嵌配置面板加载失败：{message}");
                }
                Ok(serde_json::json!({ "status": "ok" }))
            });
        }

        if path == SESSION_TOOLS_LOAD_PATH {
            let websocket_url = websocket_url.clone();
            return Box::pin(async move {
                let session_tools_load_script = prepared_session_tools_load_script();
                let response = codey_runtime_core::bridge::evaluate_script(
                    &websocket_url,
                    &session_tools_load_script,
                )
                .await
                .context("按需加载 Codey 会话工具失败")?;
                let message = runtime_value(&response)
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("会话工具加载脚本未返回状态");
                if !message.is_empty() {
                    anyhow::bail!("Codey 会话工具加载失败：{message}");
                }
                Ok(serde_json::json!({ "status": "ok" }))
            });
        }

        handler(path, payload)
    })
}

fn prepared_settings_overlay_load_script() -> Arc<str> {
    SETTINGS_OVERLAY_LOAD_SCRIPT
        .get_or_init(|| Arc::from(settings_overlay_load_script(SETTINGS_OVERLAY_SCRIPT)))
        .clone()
}

pub(crate) fn prepared_session_tools_load_script() -> Arc<str> {
    SESSION_TOOLS_LOAD_SCRIPT
        .get_or_init(|| Arc::from(session_tools_load_script(CODEY_SESSION_TOOLS_SCRIPT)))
        .clone()
}

fn lazy_settings_overlay_loader_script() -> &'static str {
    r#"(() => {
  const loadPath = "/internal/codey/settings-overlay/load";
  const existing = window.__codeySettingsOverlay;
  if (existing && typeof existing.toggle === "function" && !existing.__codeyLazyLoader) {
    return;
  }
  if (existing?.__codeyLazyLoader) return;

  // 高于后端连接加求值的预算；桥接失联时不能让加载永远挂起、吞掉后续点击。
  const loadTimeoutMs = 15000;
  let loading = null;
  let opening = false;
  const formatError = (error) => error instanceof Error
    ? `${error.name}: ${error.message}`
    : String(error || "未知错误");
  const readyOverlay = () => {
    const overlay = window.__codeySettingsOverlay;
    return overlay && overlay !== proxy && typeof overlay.toggle === "function"
      ? overlay
      : null;
  };
  const requestLoad = (retried) => Promise.resolve(
    window.__codexSessionDeleteBridge(loadPath, {}, { timeoutMs: loadTimeoutMs }),
  ).then((result) => {
    // 看门狗重建桥接会以 bridge_reinstalled 结束旧调用，新桥接已可用，重发一次。
    if (result?.code === "bridge_reinstalled" && !retried) return requestLoad(true);
    // 后端求值超时后页面仍可能执行完脚本，以浮层是否就绪为准。
    const overlay = readyOverlay();
    if (overlay) return overlay;
    if (!result || result.status !== "ok") {
      throw new Error(result?.message || "配置面板加载请求失败");
    }
    throw new Error(window.__codeyOverlayError || "未生成浮层控制器");
  });
  const proxy = {
    __codeyLazyLoader: true,
    close() {},
    isOpen() { return false; },
    load() {
      if (loading) return loading;
      if (typeof window.__codexSessionDeleteBridge !== "function") {
        return Promise.reject(new Error("Codey bridge 尚未就绪"));
      }
      // 失败的加载不能留在缓存里，否则悬停预加载失败后点击再也无法重试。
      loading = requestLoad(false).catch((error) => {
        loading = null;
        throw error;
      });
      return loading;
    },
    open() {
      this.toggle();
    },
    toggle() {
      // 预加载进行中的点击等同一次加载完成后再打开，只防止重复打开。
      if (opening) return;
      opening = true;
      void this.load().then((overlay) => {
        if (typeof overlay.open === "function") overlay.open();
        else overlay.toggle();
      }).catch((error) => {
        const message = formatError(error);
        window.__codeyOverlayError = message;
        window.alert(`Codey 内嵌配置面板加载失败：${message}`);
      }).finally(() => {
        opening = false;
      });
    },
  };
  window.__codeySettingsOverlay = proxy;
})()"#
}

fn settings_overlay_load_script(script: &str) -> String {
    let wrapped = wrap_settings_overlay(script);
    format!(
        r#"(() => {{
  const current = window.__codeySettingsOverlay;
  if (current && typeof current.toggle === "function" && !current.__codeyLazyLoader) {{
    return "";
  }}
  if (current?.__codeyLazyLoader) delete window.__codeySettingsOverlay;
  {wrapped}
  const ready = typeof window.__codeySettingsOverlay === "object"
    && typeof window.__codeySettingsOverlay.toggle === "function"
    && !window.__codeySettingsOverlay.__codeyLazyLoader;
  if (ready) return "";
  if (current?.__codeyLazyLoader) window.__codeySettingsOverlay = current;
  return String(window.__codeyOverlayError || "未生成浮层控制器");
}})()"#
    )
}

fn wrap_settings_overlay(script: &str) -> String {
    let mut wrapped = String::from(
        r#"(() => {
  window.__codeyOverlayError = "";
  try {
"#,
    );
    wrapped.push_str(script);
    wrapped.push_str(
        r#"
  } catch (error) {
    const message = error instanceof Error
      ? `${error.name}: ${error.message}${error.stack ? `\n${error.stack}` : ""}`
      : String(error);
    window.__codeyOverlayError = message;
    console.error("[Codey] settings overlay failed to load", error);
  }
})();
"#,
    );
    wrapped
}

fn session_tools_load_script(script: &str) -> String {
    format!(
        r#"(() => {{
  if (window.__codeySessionToolsInjectLoaded === true) return "";
  window.__codeySessionToolsError = "";
  try {{
{script}
  }} catch (error) {{
    const message = error instanceof Error
      ? `${{error.name}}: ${{error.message}}${{error.stack ? `\n${{error.stack}}` : ""}}`
      : String(error);
    window.__codeySessionToolsError = message;
    window.__codeySessionToolsInjectLoading = false;
    window.__codeySessionToolsInjectLoaded = false;
    console.error("[Codey] session tools failed to load", error);
  }}
  return window.__codeySessionToolsInjectLoaded === true
    ? ""
    : String(window.__codeySessionToolsError || "未生成会话工具控制器");
}})()"#
    )
}

fn runtime_value(response: &serde_json::Value) -> Option<&serde_json::Value> {
    response
        .get("result")
        .and_then(|value| value.get("result"))
        .and_then(|value| value.get("value"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetHealth {
    Healthy,
    Unhealthy,
    Busy,
    Disconnected,
}

fn target_health_from_evaluate_response(response: &serde_json::Value) -> TargetHealth {
    match runtime_value(response).and_then(serde_json::Value::as_str) {
        Some("healthy") => TargetHealth::Healthy,
        Some("busy") => TargetHealth::Busy,
        _ => TargetHealth::Unhealthy,
    }
}

pub async fn is_target_healthy(target: &InjectedTarget) -> Result<TargetHealth> {
    is_target_healthy_with_timeout(target, None).await
}

async fn is_target_healthy_with_timeout(
    target: &InjectedTarget,
    timeout: Option<Duration>,
) -> Result<TargetHealth> {
    if target.pump.is_finished() {
        return Ok(TargetHealth::Disconnected);
    }
    let result = match timeout {
        Some(timeout) => {
            codey_runtime_core::bridge::evaluate_script_with_await_promise_timeout(
                target.websocket_url(),
                bridge_health_check_script(),
                true,
                timeout,
            )
            .await
        }
        None => {
            codey_runtime_core::bridge::evaluate_script_with_await_promise(
                target.websocket_url(),
                bridge_health_check_script(),
                true,
            )
            .await
        }
    };
    // The persistent connection can close while the independent probe is running.
    if target.pump.is_finished() {
        return Ok(TargetHealth::Disconnected);
    }
    let result = result.context("检查 Codey bridge 健康状态失败")?;
    Ok(target_health_from_evaluate_response(&result))
}

pub fn target_health_error_requires_rediscovery(error: &anyhow::Error) -> bool {
    // Renderer command deadlines are deliberately inconclusive: injecting more
    // work into a busy page can make it less responsive. A Tungstenite error,
    // however, means the saved page endpoint could not carry the probe at all
    // (including HTTP upgrade failures from a replaced CDP target), so the
    // watchdog must rediscover `/json` instead of retrying the stale URL.
    error
        .downcast_ref::<tokio_tungstenite::tungstenite::Error>()
        .is_some()
}

pub fn bridge_handler<F, Fut>(handler: F) -> BridgeHandler
where
    F: Fn(String, serde_json::Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = serde_json::Value> + Send + 'static,
{
    Arc::new(move |path, payload| {
        let future = handler(path, payload);
        Box::pin(async move { Ok(future.await) })
    })
}

#[cfg(test)]
#[path = "cdp/health_tests.rs"]
mod health_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefetch_reachability_survives_failed_injection_discovery() {
        let mut prefetch = crate::target_prefetch::PrefetchDiagnostics::default();
        prefetch.reached_debug_endpoint = true;
        let mut stats = InjectionRetryStats {
            prefetch: Some(prefetch),
            ..Default::default()
        };
        stats.record_failure(InjectionPhase::DiscoverTargets, Duration::ZERO);
        assert!(
            !stats
                .into_failure(anyhow::anyhow!("unavailable"), String::new())
                .debug_endpoint_unreachable()
        );
    }

    #[test]
    fn prefetch_handoff_leaves_time_for_injection() {
        let started = tokio::time::Instant::now();
        let deadline = started + CDP_INJECTION_TIMEOUT;
        let handoff = prefetch_handoff_deadline(started, deadline);
        assert_eq!(handoff - started, Duration::from_secs(8));
        let tight = started + Duration::from_secs(5);
        assert!(tight - prefetch_handoff_deadline(started, tight) >= MINIMUM_VERIFICATION_BUDGET);
    }

    fn probe(href: &str, ready: bool) -> ReadinessProbe {
        ReadinessProbe {
            href: href.to_string(),
            bridge: ready,
            overlay: ready,
            model_patch: ready,
            overlay_error: String::new(),
        }
    }

    #[test]
    fn readiness_accepts_only_a_ready_main_window() {
        let ready = judge_readiness(probe("app://-/index.html", true), true).unwrap();
        assert_eq!(
            ready.summary(),
            serde_json::json!({"url": "app://-/index.html", "modelPatch": true})
        );
        // 模型补丁缺失只影响增强，不阻断注入。
        let mut without_patch = probe("app://-/index.html?initialRoute=%2Flocal%2Fx", true);
        without_patch.model_patch = false;
        assert!(judge_readiness(without_patch, true).is_ok());

        let href = "app://-/detached-window.html?initialRoute=%2Fdetached-window";
        let failure = judge_readiness(probe(href, true), true).unwrap_err();
        assert!(failure.reinstall, "{href}");
        assert_eq!(
            safe_injection_error_summary(&failure.error),
            "注入目标是 Codex 辅助窗口，已改选主窗口"
        );

        // 首次导航尚未提交：保留桥接等待，不重装。
        for (href, ready) in [("about:blank", true), ("", false), ("ABOUT:BLANK", false)] {
            let failure = judge_readiness(probe(href, ready), true).unwrap_err();
            assert!(!failure.reinstall, "{href}");
            assert_eq!(
                safe_injection_error_summary(&failure.error),
                "Codex 页面尚未完成首次导航"
            );
        }

        let mut missing_overlay = probe("app://-/index.html", true);
        missing_overlay.overlay = false;
        missing_overlay.overlay_error = "TypeError: boom".to_string();
        let failure = judge_readiness(missing_overlay, true).unwrap_err();
        assert!(failure.reinstall);
        assert!(failure.error.to_string().contains("TypeError: boom"));
        assert_eq!(
            safe_injection_error_summary(&failure.error),
            "Codey 浮层未就绪"
        );
    }

    #[test]
    fn blank_document_without_persistent_scripts_requires_bridge_reinstall() {
        for (href, ready) in [("about:blank", true), ("", false), (" ABOUT:BLANK ", false)] {
            let failure = judge_readiness(probe(href, ready), false).unwrap_err();
            assert!(failure.reinstall, "{href:?}");
            assert_eq!(
                safe_injection_error_summary(&failure.error),
                "空白文档缺少持久新文档脚本，需重新安装桥接"
            );
        }
        assert!(judge_readiness(probe("app://-/index.html", true), false).is_ok());
    }

    #[test]
    fn readiness_probe_script_reports_page_state_synchronously() {
        let harness = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
const script = JSON.parse(process.argv[1]);
const run = (window, href) => JSON.parse(vm.runInContext(script, vm.createContext({
  window, location: { href },
})));
const empty = run({}, "about:blank");
assert.deepEqual(empty, {
  href: "about:blank", bridge: false, overlay: false, modelPatch: false, overlayError: "",
});
const ready = run({
  __codexSessionDeleteBridge() {},
  __codeySettingsOverlay: { toggle() {} },
  __codeyModelWhitelistPatch: { apply() {} },
  __codeyOverlayError: "x".repeat(400),
}, "app://-/index.html");
assert.equal(ready.bridge && ready.overlay && ready.modelPatch, true);
assert.equal(ready.overlayError.length, 300);
assert.equal(run({ __codeySettingsOverlay: null }, "app://-/index.html").overlay, false);
"#;
        let output = std::process::Command::new("node")
            .args([
                "-e",
                harness,
                &serde_json::to_string(READINESS_PROBE_SCRIPT).unwrap(),
            ])
            .output()
            .expect("Node should run the readiness probe harness");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    async fn readiness_probe_reads_one_synchronous_evaluate() {
        use futures_util::{SinkExt, StreamExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let message = socket.next().await.unwrap().unwrap();
            let request: serde_json::Value =
                serde_json::from_str(message.to_text().unwrap()).unwrap();
            assert_eq!(request["method"], "Runtime.evaluate");
            assert_eq!(request["params"]["awaitPromise"], false);
            assert_eq!(request["params"]["expression"], READINESS_PROBE_SCRIPT);
            let value = serde_json::json!({
                "href": "app://-/index.html", "bridge": true, "overlay": true,
            })
            .to_string();
            socket
                .send(tokio_tungstenite::tungstenite::Message::Text(
                    serde_json::json!({"id": request["id"], "result": {"result": {"value": value}}})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
        });
        let response = probe_readiness(
            &format!("ws://{address}"),
            tokio::time::Instant::now() + CDP_INJECTION_TIMEOUT,
        )
        .await
        .unwrap();
        server.await.unwrap();
        let probe =
            judge_readiness(ReadinessProbe::from_response(&response).unwrap(), true).unwrap();
        assert!(!probe.model_patch);
    }

    #[tokio::test]
    async fn readiness_probe_with_insufficient_budget_fails_before_connecting() {
        let error = probe_readiness(
            "ws://127.0.0.1:9/devtools/page/never",
            tokio::time::Instant::now() + READINESS_PROBE_MIN_BUDGET,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("剩余注入预算不足"), "{error:#}");
        let detail = injection_deadline_detail(
            InjectionPhase::VerifyReadiness,
            CDP_INJECTION_TIMEOUT,
            CDP_INJECTION_TIMEOUT,
            Duration::ZERO,
        );
        assert!(detail.contains("phase=verifyReadiness"));
        assert!(detail.contains("attemptMs=30000"));
        assert!(detail.contains("remainingMs=0"));
    }

    #[test]
    fn endpoint_unreachable_only_when_every_attempt_failed_to_enumerate_targets() {
        for (phases, unreachable) in [
            (vec![InjectionPhase::DiscoverTargets; 3], true),
            (vec![InjectionPhase::SelectTarget], false),
            (
                vec![
                    InjectionPhase::SelectTarget,
                    InjectionPhase::DiscoverTargets,
                ],
                false,
            ),
            (vec![InjectionPhase::InstallBridge], false),
            (vec![InjectionPhase::VerifyReadiness], false),
            (vec![InjectionPhase::ReadStatuses], false),
            (
                vec![
                    InjectionPhase::InstallBridge,
                    InjectionPhase::DiscoverTargets,
                ],
                false,
            ),
        ] {
            let mut stats = InjectionRetryStats::default();
            for phase in &phases {
                stats.attempts += 1;
                stats.record_failure(*phase, Duration::from_millis(10));
            }
            let failure = stats.into_failure(anyhow::anyhow!("x"), "detail".to_string());
            assert_eq!(
                failure.debug_endpoint_unreachable(),
                unreachable,
                "{phases:?}"
            );
            assert_eq!(failure.detail(), Some("detail"));
        }
    }

    #[test]
    fn injection_retry_stats_keep_each_phase_and_bridge_rounds() {
        let mut stats = InjectionRetryStats::default();
        stats.record_failure(InjectionPhase::DiscoverTargets, Duration::from_millis(10));
        stats.record_failure(InjectionPhase::SelectTarget, Duration::from_millis(20));
        stats.record_failure(InjectionPhase::InstallBridge, Duration::from_millis(30));
        stats.record_failure(InjectionPhase::VerifyReadiness, Duration::from_millis(40));
        stats.record_failure(InjectionPhase::ReadStatuses, Duration::from_millis(50));
        assert_eq!(stats.phase_failures, [1, 1, 1, 1, 1]);
        assert_eq!(stats.bridge_failures(), 3);
        assert_eq!(stats.failure_expense_ms, 150);
        assert_eq!(
            stats.last_failure_phase.map(InjectionPhase::key),
            Some("readStatuses")
        );
    }

    #[test]
    fn injection_deadline_detail_names_phase_and_remaining_budget() {
        let detail = injection_deadline_detail(
            InjectionPhase::VerifyReadiness,
            CDP_INJECTION_TIMEOUT,
            CDP_INJECTION_TIMEOUT,
            Duration::ZERO,
        );
        assert!(detail.contains("phase=verifyReadiness"), "{detail}");
        assert!(detail.contains("attemptMs=30000"), "{detail}");
        assert!(detail.contains("remainingMs=0"), "{detail}");
    }

    #[test]
    fn injection_failure_detail_keeps_the_full_bounded_error_chain() {
        let error = anyhow::anyhow!("inner cause").context("outer context");
        assert_eq!(
            injection_failure_detail(&error),
            "outer context: inner cause"
        );
        let huge = anyhow::anyhow!("x".repeat(MAX_INJECTION_DETAIL_CHARS * 2));
        assert_eq!(
            injection_failure_detail(&huge).chars().count(),
            MAX_INJECTION_DETAIL_CHARS
        );
    }

    #[tokio::test]
    async fn injection_retry_reuses_the_live_bridge_while_overlay_becomes_ready() {
        check_blank_page_bridge_retry(false).await;
    }

    #[tokio::test]
    async fn injection_retry_discards_the_blank_page_bridge_after_page_enable_timeout() {
        check_blank_page_bridge_retry(true).await;
    }

    async fn check_blank_page_bridge_retry(page_enable_times_out: bool) {
        use futures_util::{SinkExt, StreamExt};
        use serde_json::{Value, json};
        use tokio::net::TcpListener;
        use tokio_tungstenite::{accept_async, tungstenite::Message};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut pump = accept_async(stream).await.unwrap();
            for id in 1..=7 {
                if page_enable_times_out && id == 6 {
                    continue;
                }
                let command = pump.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
                assert_eq!(command["id"], id);
                if page_enable_times_out && id == 5 {
                    assert_eq!(command["method"], "Page.enable");
                    continue;
                }
                let result = if command["method"] == "Page.addScriptToEvaluateOnNewDocument" {
                    json!({"identifier": "bridge-document-script"})
                } else {
                    json!({})
                };
                pump.send(Message::Text(
                    json!({"id": id, "result": result}).to_string().into(),
                ))
                .await
                .unwrap();
            }
            let probe_hrefs = ["about:blank", "app://-/index.html"];
            for href in probe_hrefs
                .into_iter()
                .take(if page_enable_times_out { 1 } else { 2 })
            {
                let value = json!({"href":href, "bridge":true, "overlay":true}).to_string();
                let (stream, _) = listener.accept().await.unwrap();
                let mut probe = accept_async(stream).await.unwrap();
                let command = probe.next().await.unwrap().unwrap();
                let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
                assert_eq!(command["method"], "Runtime.evaluate");
                probe
                    .send(Message::Text(
                        json!({
                            "id": command["id"], "result": {"result": {"value": value}}
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
            }
            while pump.next().await.is_some() {}
        });
        let handler = bridge_handler(|_, _| async { json!({"status": "ok"}) });
        let pump = codey_runtime_core::bridge::install_bridge(
            &url,
            codey_runtime_core::bridge::BRIDGE_BINDING_NAME,
            handler.clone(),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(pump.persistent_scripts_registered(), !page_enable_times_out);
        let retained = EstablishedInjection {
            target_id: "page-1".into(),
            websocket_url: url.into(),
            pump,
            install_probe: None,
        };
        let scripts = PreparedInjectionScripts {
            scripts: Arc::from([]),
            descriptors: Arc::from([]),
            disable_pet: false,
        };
        let phase = AtomicU8::new(InjectionPhase::InstallBridge as u8);
        let deadline = tokio::time::Instant::now() + CDP_INJECTION_TIMEOUT;
        // Port zero cannot serve target discovery: either attempt reconnecting
        // instead of polling the retained bridge makes this scenario fail.
        let first = run_injection_attempt(
            Some(retained),
            None,
            0,
            handler.clone(),
            &scripts,
            &phase,
            deadline,
        )
        .await;
        if page_enable_times_out {
            let AttemptOutcome::Retry {
                retained: None,
                error,
            } = first
            else {
                panic!("the blank page bridge should be discarded after Page.enable times out");
            };
            assert!(error.to_string().contains("空白文档缺少持久新文档脚本"));
            server.await.unwrap();
            return;
        }
        let AttemptOutcome::Retry {
            retained: Some(retained),
            ..
        } = first
        else {
            panic!("overlay readiness should retain the installed bridge");
        };
        assert_eq!(
            InjectionPhase::from_raw(phase.load(Ordering::Acquire)).key(),
            "verifyReadiness"
        );
        let second =
            run_injection_attempt(Some(retained), None, 0, handler, &scripts, &phase, deadline)
                .await;
        let AttemptOutcome::Injected { target, .. } = second else {
            panic!("the next poll should use the same bridge");
        };
        target.close().await;
        server.await.unwrap();
    }

    #[test]
    fn user_scripts_run_once_per_document_and_retry_after_failure() {
        let scripts = prepare_injection_scripts(
            false,
            false,
            false,
            false,
            &["window.attempts = (window.attempts || 0) + 1; if (window.fail) throw new Error('retry');".to_string()],
        );
        let harness = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
const script = JSON.parse(process.argv[1]);
const context = () => vm.createContext({ window: {}, console: { error() {} } });
const page = context();
page.window.fail = true;
vm.runInContext(script, page);
assert.equal(page.window.__codeyInjectionStatus['user-script-1'].status, 'failed');
page.window.fail = false;
vm.runInContext(script, page);
vm.runInContext(script, page);
assert.equal(page.window.attempts, 2);
assert.equal(page.window.__codeyInjectionStatus['user-script-1'].status, 'executed');
const nextPage = context();
vm.runInContext(script, nextPage);
vm.runInContext(script, nextPage);
assert.equal(nextPage.window.attempts, 1);
"#;
        let output = std::process::Command::new("node")
            .args([
                "-e",
                harness,
                &serde_json::to_string(&scripts.scripts[1]).unwrap(),
            ])
            .output()
            .expect("Node should run the generated user script");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn injection_deadline_leaves_time_for_slow_windows_renderer_startup() {
        assert_eq!(CDP_INJECTION_TIMEOUT, Duration::from_secs(30));
    }

    #[test]
    fn cdp_target_summary_keeps_shape_but_redacts_query_and_fragment() {
        let targets = vec![CdpTarget {
            id: "page-1".to_string(),
            target_type: "page".to_string(),
            title: "private task title".to_string(),
            url: "app://-/index.html?token=secret#private".to_string(),
            web_socket_debugger_url: Some("ws://127.0.0.1/devtools/page/1".to_string()),
        }];

        let summary = summarize_cdp_targets(&targets);

        assert!(summary.contains("app://-/index.html"));
        assert!(summary.contains("ws:true"));
        assert!(!summary.contains("secret"));
        assert!(!summary.contains("private"));
        assert!(!summary.contains("task title"));
        assert!(!summary.contains("127.0.0.1"));
    }

    #[test]
    fn injection_error_summary_does_not_persist_renderer_or_script_secrets() {
        let target_error = anyhow::anyhow!(
            "没有找到 renderer；CDP targets=[{{type:page,url:\"app://-/index.html\",ws:true}}]: secret title"
        );
        let script_error = anyhow::anyhow!(
            "timed out waiting for CDP command Runtime.evaluate: token=secret stack=/private/path"
        );

        let target_summary = safe_injection_error_summary(&target_error);
        let script_summary = safe_injection_error_summary(&script_error);

        assert!(target_summary.contains("app://-/index.html"));
        assert!(!target_summary.contains("secret title"));
        assert_eq!(script_summary, "CDP 命令未在单次响应预算内完成");
        assert!(!script_summary.contains("secret"));
        assert!(!script_summary.contains("private"));
    }

    #[test]
    fn overlay_wrapper_records_runtime_errors() {
        let wrapped = wrap_settings_overlay("throw new Error('boom');");
        assert!(wrapped.contains("window.__codeyOverlayError = message"));
        assert!(wrapped.contains("throw new Error('boom');"));
    }

    #[test]
    fn extracts_runtime_evaluate_primitive_value() {
        let response = serde_json::json!({
            "result": { "result": { "type": "boolean", "value": true } }
        });
        assert_eq!(runtime_value(&response), Some(&serde_json::json!(true)));
    }

    #[test]
    fn target_health_parses_tri_state_probe_results() {
        let response = |value: serde_json::Value| {
            serde_json::json!({
                "result": { "result": { "type": "string", "value": value } }
            })
        };
        assert_eq!(
            target_health_from_evaluate_response(&response(serde_json::json!("healthy"))),
            TargetHealth::Healthy
        );
        assert_eq!(
            target_health_from_evaluate_response(&response(serde_json::json!("busy"))),
            TargetHealth::Busy
        );
        for value in ["missing", "unhealthy"] {
            assert_eq!(
                target_health_from_evaluate_response(&response(serde_json::json!(value))),
                TargetHealth::Unhealthy
            );
        }
        // Legacy boolean and missing values degrade to unhealthy, never busy,
        // so a genuinely absent bridge still triggers reinjection.
        assert_eq!(
            target_health_from_evaluate_response(&response(serde_json::json!(false))),
            TargetHealth::Unhealthy
        );
        assert_eq!(
            target_health_from_evaluate_response(&serde_json::json!({})),
            TargetHealth::Unhealthy
        );
    }

    #[test]
    fn websocket_upgrade_errors_require_target_rediscovery_but_timeouts_do_not() {
        let response = tokio_tungstenite::tungstenite::http::Response::builder()
            .status(tokio_tungstenite::tungstenite::http::StatusCode::INTERNAL_SERVER_ERROR)
            .body(Some(Vec::new()))
            .unwrap();
        let websocket_error =
            anyhow::Error::new(tokio_tungstenite::tungstenite::Error::Http(response))
                .context("failed to connect CDP websocket");
        assert!(target_health_error_requires_rediscovery(&websocket_error));

        let renderer_timeout = anyhow::anyhow!("timed out waiting for CDP command");
        assert!(!target_health_error_requires_rediscovery(&renderer_timeout));
    }

    #[test]
    fn model_whitelist_refresh_script_retries_and_verifies_the_expected_snapshot() {
        let script = model_whitelist_refresh_script(&serde_json::json!({
            "status": "ok",
            "model": "provider-\"quoted",
            "default_model": "provider-\"quoted",
            "models": ["gpt-5.6-sol", "provider-\"quoted"],
            "model_metadata": [{
                "model": "provider-\"quoted",
                "display_name": "Provider / provider-\"quoted",
                "provider_id": "provider",
                "source_model": "provider-\"quoted"
            }]
        }));

        assert!(script.contains("window.__codeyModelWhitelistPatch"));
        assert!(script.contains("await patch.setCatalog(expectedCatalog)"));
        assert!(script.contains("patch.delivery()"));
        assert!(script.contains("patch.snapshot()"));
        assert!(!script.contains("patch.refresh()"));
        assert!(!script.contains("/codex-model-catalog"));
        assert!(script.contains("[0, 80, 200, 500, 1000, 2000]"));
        assert!(script.contains("model_metadata"));
        assert!(script.contains(r#"provider-\"quoted"#));
        assert!(script.contains("snapshot.defaultModel === expectedDefaultModel"));
        assert!(script.contains("delivery.responsePatchInstalled"));
        assert!(script.contains("catalogAccepted"));
        assert!(script.contains("} else if (catalogAccepted(delivery)) {"));
        assert!(script.contains(
            "return JSON.stringify({ ok: true, delivered: \"deferred\", snapshot, delivery });"
        ));
        assert!(!script.contains("deferredDelivery"));
        assert!(!script.contains("Keep retrying"));
    }

    #[test]
    fn model_whitelist_refresh_response_requires_a_verified_result() {
        let success = serde_json::json!({
            "result": {
                "result": {
                    "type": "string",
                    "value": r#"{"ok":true,"delivered":"active","snapshot":{"loaded":true},"delivery":{"queryEntries":1}}"#
                }
            }
        });
        let outcome = verify_model_whitelist_refresh_response(&success).unwrap();
        assert!(!outcome.deferred);
        let mismatch = serde_json::json!({
            "result": {
                "result": {
                    "type": "string",
                    "value": r#"{"ok":false,"error":"模型白名单快照与已保存配置不一致（responsePatchInstalled=false）"}"#
                }
            }
        });
        let error = verify_model_whitelist_refresh_response(&mismatch).unwrap_err();
        assert!(format!("{error:#}").contains("快照与已保存配置不一致"));
        assert!(format!("{error:#}").contains("responsePatchInstalled=false"));
    }

    #[test]
    fn model_whitelist_refresh_response_reports_a_deferred_delivery() {
        let deferred = serde_json::json!({
            "result": {
                "result": {
                    "type": "string",
                    "value": r#"{"ok":true,"delivered":"deferred","snapshot":{"loaded":true},"delivery":{"queryEntries":0}}"#
                }
            }
        });
        let outcome = verify_model_whitelist_refresh_response(&deferred).unwrap();
        assert!(outcome.deferred);
    }

    #[test]
    fn core_scripts_share_one_cdp_document_script_and_user_scripts_stay_isolated() {
        let prepared = prepare_injection_scripts(
            true,
            false,
            false,
            false,
            &["".to_string(), "window.userScriptRan = true;".to_string()],
        );

        assert_eq!(prepared.scripts.len(), 2);
        let core = &prepared.scripts[0];
        assert!(core.contains("window.__codeyBridgeHelpersInstalled"));
        assert!(!core.contains("__codeyGitRequestGuard"));
        assert!(!core.contains("__codeyWindowsWmiSamplerGuard"));
        assert!(core.contains("window.__codeyModelWhitelistPatch"));
        assert!(core.contains("1.5x speed, increased usage"));
        let shared_runtime_offset = core
            .find("window.__codeySharedRuntime=Object.freeze")
            .expect("bridge helpers must initialize the shared runtime");
        let locale_offset = core
            .find("__codeyDefaultChineseLocale")
            .expect("locale bootstrap must be part of renderer-controls");
        let renderer_offset = core
            .find("window.__codeyRendererCoreLoaded")
            .expect("renderer bootstrap must be part of renderer-controls");
        assert!(shared_runtime_offset < locale_offset);
        assert!(locale_offset < renderer_offset);
        assert!(core.contains("window.__codeyRendererCoreLoaded"));
        assert!(core.contains(r#"["false"][0]==="true""#));
        assert!(core.contains(SETTINGS_OVERLAY_LOAD_PATH));
        assert!(core.contains(SESSION_TOOLS_LOAD_PATH));
        assert!(core.contains("__codeyLazyLoader"));
        assert!(!core.contains("codey-settings-overlay-host"));
        assert!(!core.contains("hardDeletedMessageKeys"));
        assert!(core.len() < SETTINGS_OVERLAY_SCRIPT.len());
        assert!(!core.contains("plugin-marketplace-compatibility"));
        assert!(core.contains("window.__codeyInjectionStatus"));
        assert!(prepared.scripts[1].contains("window.userScriptRan = true;"));
        assert!(prepared.scripts[1].contains(r#"status = "executed""#));
        assert!(prepared.scripts[1].contains("用户脚本 1 injection failed"));
        assert_eq!(prepared.descriptors.len(), 9);
        assert!(
            !prepared
                .descriptors
                .iter()
                .any(|descriptor| descriptor.id == "quota-notice-dismiss")
        );
        assert_eq!(prepared.descriptors[8].id, "user-script-1");
        assert_eq!(prepared.descriptors[8].source, "user");
        assert_eq!(
            prepared.descriptors[0].visibility,
            InjectionScriptVisibility::Internal
        );
        assert_eq!(prepared.descriptors[5].id, "renderer-controls");
        assert_eq!(
            prepared.descriptors[5].visibility,
            InjectionScriptVisibility::Internal
        );
        assert_eq!(
            prepared.descriptors[8].visibility,
            InjectionScriptVisibility::Feature
        );
        assert_eq!(prepared.descriptors[7].id, "conversation-stats");
        assert_eq!(prepared.descriptors[7].name, "对话用量");
        assert_eq!(
            prepared.descriptors[7].visibility,
            InjectionScriptVisibility::Feature
        );
        let snapshot_script = injection_status_snapshot_script(&prepared.descriptors);
        assert!(snapshot_script.contains("bridge-helpers"));
        assert!(snapshot_script.contains("effective: false"));
        assert!(snapshot_script.contains("entry.status = \"inactive\""));
        assert!(snapshot_script.contains("[\"executed\", \"effective\", \"inactive\"].includes"));
        assert!(snapshot_script.contains("Object.prototype.hasOwnProperty.call"));
        assert!(snapshot_script.contains("模型列表响应补丁已安装"));
        assert!(!snapshot_script.contains("插件市场桥接已接管"));
        assert!(snapshot_script.contains("对话用量统计条已就绪"));
        assert!(snapshot_script.contains("等待对话建立"));
        assert!(snapshot_script.contains("尚未订阅对话用量"));
        assert!(snapshot_script.contains("for (const delay of [50, 200, 750])"));
        assert!(!snapshot_script.contains("user-script-1\": () =>"));
        let overlay_load_script = prepared_settings_overlay_load_script();
        assert!(overlay_load_script.contains("codey-settings-overlay-host"));
        assert!(overlay_load_script.contains("codey-overlay-root"));
        assert!(overlay_load_script.contains("codey-overlay-modal-container"));
        assert!(overlay_load_script.contains("@layer"));
        assert!(overlay_load_script.contains("data-theme"));
        assert!(overlay_load_script.contains("--accent:"));
        assert!(overlay_load_script.contains("delete window.__codeySettingsOverlay"));
        assert!(
            overlay_load_script.contains("window.__codeySettingsOverlay = current"),
            "a failed bundle evaluation must restore the lazy loader for retry"
        );
        let session_tools_load_script = prepared_session_tools_load_script();
        assert!(session_tools_load_script.contains("window.__codeySessionToolsInjectLoaded"));
        assert!(
            session_tools_load_script.contains("window.__codeySessionToolsInjectLoading = false")
        );
        // 压缩会改写内部标识符，锚点必须用不会被改名的 window 属性。
        assert!(session_tools_load_script.contains("__codeyDeleteSelectedMessages"));
    }

    #[test]
    fn disabled_local_router_installs_only_native_model_selection_mode() {
        let prepared = prepare_injection_scripts(false, false, false, false, &[]);

        assert!(
            prepared
                .descriptors
                .iter()
                .any(|descriptor| descriptor.id == "model-whitelist")
        );
        assert!(prepared.scripts[0].contains("window.__codeyNativeModelSelectionOnly = true;"));
        assert!(prepared.scripts[0].contains("window.__codeyBridgeHelpersInstalled"));
        assert!(
            prepared
                .descriptors
                .iter()
                .any(|descriptor| descriptor.id == "settings-overlay-loader")
        );
    }

    #[test]
    fn quota_unlock_is_injected_at_document_start_only_when_enabled() {
        let enabled = prepare_injection_scripts(false, false, false, true, &[]);
        assert!(
            enabled
                .descriptors
                .iter()
                .any(|descriptor| descriptor.id == "quota-unlock"
                    && descriptor.name == "额度用尽后仍可发送"
                    && descriptor.visibility == InjectionScriptVisibility::Feature)
        );
        assert!(enabled.scripts[0].contains("__codeyQuotaUnlock"));
        assert!(enabled.scripts[0].contains("__codeyNativeJsonParse"));

        let disabled = prepare_injection_scripts(false, false, false, false, &[]);
        assert!(
            !disabled
                .descriptors
                .iter()
                .any(|descriptor| descriptor.id == "quota-unlock")
        );
        assert!(!disabled.scripts[0].contains("__codeyNativeJsonParse"));
    }

    #[test]
    fn renderer_controls_require_live_rpc_only_for_hosted_managers() {
        let prepared = prepare_injection_scripts(false, false, false, true, &[]);
        let script = injection_status_snapshot_script(&prepared.descriptors);
        let harness = r#"
const assert = require('node:assert/strict');
const vm = require('node:vm');
const controls = { status: 'executed' }, quota = { status: 'executed' };
let client = null, enabled = true;
const window = {
  __codeyInjectionStatus: { 'renderer-controls': controls, 'quota-unlock': quota },
  __codeyRendererCoreLoaded: true, __codeyRendererScan() {}, __codeyLoadSessionTools() {},
  __codeyDefaultChineseLocale: { snapshot: () => ({ locale: 'zh-CN', statsigClientsPatched: 2 }) },
  __codeySharedRuntime: { appServerRequestClient: () => client },
  __codeyQuotaUnlock: { status: () => ({ enabled }) },
};
const check = () => vm.runInNewContext(process.argv[1], { window, setTimeout: fn => fn() });
(async () => {
  await check();
  assert.equal(controls.status, 'effective');
  assert.match(controls.detail, /默认中文/);
  window.__codeyAppServerManagerHosted = true;
  await check();
  assert.equal(controls.status, 'executed');
  assert.match(controls.detail, /RPC/);
  client = { sendRequest() {} };
  await check();
  assert.equal(controls.status, 'effective');
  assert.match(controls.detail, /默认中文/);
  assert.equal(quota.status, 'effective');
  client = null;
  enabled = false;
  await check();
  assert.equal(controls.status, 'executed');
  assert.match(controls.detail, /RPC/);
  assert.equal(quota.status, 'inactive');
})().catch(error => { console.error(error); process.exitCode = 1; });
"#;
        let output = std::process::Command::new("node")
            .args(["-e", harness, &script])
            .output()
            .expect("Node 应能执行注入状态探针");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn injection_statuses_preserve_script_order_and_report_missing_entries() {
        let prepared = prepare_injection_scripts(
            true,
            false,
            false,
            false,
            &["window.userScriptRan = true;".to_string()],
        );
        let reported = vec![
            RuntimeInjectionStatus {
                id: "user-script-1".to_string(),
                status: "failed".to_string(),
                detail: None,
                error: Some("boom".repeat(200)),
            },
            RuntimeInjectionStatus {
                id: "bridge-helpers".to_string(),
                status: "effective".to_string(),
                detail: Some("桥接函数可调用".to_string()),
                error: None,
            },
            RuntimeInjectionStatus {
                id: "security-warning-shield".to_string(),
                status: "inactive".to_string(),
                detail: Some("控制器已就绪，当前屏蔽策略关闭".to_string()),
                error: None,
            },
        ];

        let statuses = reconcile_injection_statuses(&prepared.descriptors, reported);

        assert_eq!(statuses.len(), prepared.descriptors.len());
        assert_eq!(statuses[0].id, "bridge-helpers");
        assert_eq!(statuses[0].status, "effective");
        assert_eq!(statuses[0].detail.as_deref(), Some("桥接函数可调用"));
        assert_eq!(statuses[1].id, "model-whitelist");
        assert_eq!(statuses[1].status, "unknown");
        assert_eq!(statuses[3].id, "security-warning-shield");
        assert_eq!(statuses[3].status, "inactive");
        assert_eq!(
            statuses.last().map(|status| status.id.as_str()),
            Some("user-script-1")
        );
        assert_eq!(
            statuses.last().map(|status| status.status.as_str()),
            Some("failed")
        );
        assert_eq!(
            statuses
                .last()
                .and_then(|status| status.error.as_deref())
                .map(str::chars)
                .map(Iterator::count),
            Some(MAX_INJECTION_ERROR_CHARS)
        );
    }

    #[test]
    fn failed_settings_overlay_bundle_restores_the_lazy_loader() {
        let script = settings_overlay_load_script("throw new Error('bundle failed');");

        let delete_index = script
            .find("delete window.__codeySettingsOverlay")
            .expect("lazy loader should be removed before evaluating the bundle");
        let restore_index = script
            .find("window.__codeySettingsOverlay = current")
            .expect("lazy loader should be restored when the bundle is not ready");

        assert!(restore_index > delete_index);
        assert!(script.contains("if (ready) return \"\""));
    }
}
