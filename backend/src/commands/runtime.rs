use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, atomic::Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::oneshot;

#[cfg(windows)]
use super::ensure_windows_codex_app_path;
use super::webhooks::{
    RecentSessionScanTask, await_recent_session_scan, start_recent_session_scan,
    start_waiting_webhook_watcher, stop_waiting_webhook_watcher, webhook_watcher_should_run,
};
use super::{
    AppState, RestartInProgressGuard, ScheduledRestart, has_saved_third_party_model_list,
    make_bridge_handler, prepare_routes_for_current_launch, runtime_requires_restart,
    spawn_background_startup_model_sync, sync_provider_models_for_launch,
};
use crate::channel_launch_choice::{self, Choice, Conflict};
use crate::codex_config::codex_home;
use crate::error_log;
use crate::launcher::{CodexExit, CodeyRuntime, restore_previous_runtime_state};
use crate::session_provider_migrate::Request;

#[cfg(any(windows, test))]
mod crash_recovery;
#[cfg(any(windows, test))]
pub(super) use crash_recovery::CrashRecoveryBudget;

const CODEX_APP_VERSION_CACHE_TTL: Duration = Duration::from_secs(30);

fn codey_launch_id() -> &'static str {
    static LAUNCH_ID: OnceLock<String> = OnceLock::new();
    LAUNCH_ID.get_or_init(|| {
        let started_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis());
        format!("{}-{started_ms}", std::process::id())
    })
}

pub(super) fn current_update_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        std::env::consts::OS
    }
}

pub(super) struct CodexAppVersionCache {
    runtime_app_path: Option<PathBuf>,
    configured_app_path: String,
    version: String,
    checked_at: Option<Instant>,
    generation: u64,
    refreshing: bool,
}

#[cfg(test)]
impl CodexAppVersionCache {
    pub(super) fn primed(configured_app_path: String) -> Self {
        let now = Instant::now();
        Self {
            runtime_app_path: None,
            configured_app_path,
            version: String::new(),
            checked_at: Some(now),
            generation: 0,
            refreshing: false,
        }
    }
}

fn runtime_feature_status_value(
    fast_context_tools_active: bool,
    subagent_optimization_active: bool,
    active_notification_channel_count: usize,
) -> Value {
    json!({
        "fastContextToolsActive": fast_context_tools_active,
        "subagentOptimizationActive": subagent_optimization_active,
        "notificationChannelsActive": active_notification_channel_count > 0,
        "activeNotificationChannelCount": active_notification_channel_count,
    })
}

pub async fn runtime_status(state: &Arc<AppState>) -> Result<Value, String> {
    runtime_status_with_options(state, false).await
}

pub(super) async fn runtime_status_with_options(
    state: &Arc<AppState>,
    refresh_injection_status: bool,
) -> Result<Value, String> {
    runtime_status_at(state, refresh_injection_status, codex_home()).await
}

async fn runtime_status_at(
    state: &Arc<AppState>,
    refresh_injection_status: bool,
    home: &std::path::Path,
) -> Result<Value, String> {
    let runtime = state.runtime.lock().await.clone();
    // 先读取运行时状态，避免持配置读锁跨 await 阻塞后续配置写入。
    let subagent_restart_config = match runtime.as_ref() {
        Some(runtime) => runtime.subagent_restart_config().await,
        None => None,
    };
    let config = state.config.read().await;
    let channel_config = config.selected_channel_id.is_some().then(|| config.clone());
    let snapshot = config.current_provider_snapshot.as_ref();
    let active_provider_id = snapshot
        .map(|snapshot| snapshot.id.clone())
        .unwrap_or_default();
    let configured_codex_app_path = config.codex_app_path.clone();
    let official_account_available = config.official_account_available_this_launch;
    let official_account_status = config.official_account_status_this_launch;
    let runtime_codex_app_path = runtime
        .as_ref()
        .map(|runtime| runtime.codex_app_path.clone());
    let apply_status = super::config_apply::status(state);
    let restart_required = runtime.as_ref().is_some_and(|runtime| {
        runtime_requires_restart(runtime, subagent_restart_config.as_ref(), &config)
    });
    let fast_context_tools_active = runtime
        .as_ref()
        .is_some_and(|runtime| runtime.applied_config.fast_context_tools);
    let subagent_optimization_active = runtime
        .as_ref()
        .is_some_and(|runtime| runtime.applied_config.subagent_optimization);
    let configured_notification_channel_count = config.webhook.enabled_channel_count();
    drop(config);
    let channel_notice = if let Some(config) = channel_config {
        let home = home.to_path_buf();
        tokio::task::spawn_blocking(move || crate::channels::list(&home, &config))
            .await
            .map_err(|error| format!("读取渠道状态任务异常退出：{error}"))?
            .map_err(|error| error.to_string())?
            .notice
    } else {
        None
    };
    let notification_watcher_active = runtime.is_some()
        && state
            .waiting_watcher_task
            .lock()
            .await
            .as_ref()
            .is_some_and(|task| !task.is_finished());
    let active_notification_channel_count = if notification_watcher_active {
        configured_notification_channel_count
    } else {
        0
    };
    let mut status = json!({
        "configApply": apply_status,
        "running": runtime.is_some(),
        "appVersion": env!("CARGO_PKG_VERSION"),
        "codeyLaunchId": codey_launch_id(),
        "clientPlatform": current_update_platform(),
        "activeProviderId": active_provider_id,
        "channelNotice": channel_notice,
        "officialAccountAvailable": official_account_available,
        "officialAccountStatus": official_account_status,
        "restartRequired": restart_required,
        "restartInProgress": state.restart_in_progress.load(Ordering::Acquire),
    });
    if let (Some(status), Some(feature_status)) = (
        status.as_object_mut(),
        runtime_feature_status_value(
            fast_context_tools_active,
            subagent_optimization_active,
            active_notification_channel_count,
        )
        .as_object(),
    ) {
        status.extend(feature_status.clone());
    }
    let codex_app_version =
        codex_app_version_for_status(state, runtime_codex_app_path, configured_codex_app_path)
            .await;
    if let Some(object) = status.as_object_mut() {
        object.insert("codexAppVersion".into(), Value::String(codex_app_version));
    }
    if let Some(error) = state.startup_error.read().await.clone()
        && let Some(object) = status.as_object_mut()
    {
        object.insert("startupError".into(), Value::String(error));
    }
    if let Some(runtime) = runtime.as_ref()
        && let Some(object) = status.as_object_mut()
    {
        object.insert(
            "codexAppPath".into(),
            Value::String(runtime.codex_app_path.to_string_lossy().to_string()),
        );
        object.insert(
            "maintenance".into(),
            serde_json::to_value(&runtime.maintenance)
                .expect("maintenance status must be JSON-serializable"),
        );
        let injection_statuses = if refresh_injection_status {
            runtime.refresh_injection_statuses().await
        } else {
            runtime.injection_statuses.read().await.clone()
        };
        let mut injection_statuses = serde_json::to_value(injection_statuses.as_ref())
            .expect("injection statuses must be JSON-serializable");
        injection_statuses
            .as_array_mut()
            .expect("injection statuses must be an array")
            .push(crate::renderer_asset_patch::component_status());
        object.insert("injectionScripts".into(), injection_statuses);
    }
    Ok(status)
}

#[tokio::test]
async fn channels_runtime_status_surfaces_missing_selection_notice() {
    let (home, mut config) = crate::channels::tests::fixture();
    config.selected_channel_id = Some("provider:removed".into());
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(home.path().join("codey.json")),
        config: tokio::sync::RwLock::new(config),
        ..AppState::default()
    });
    state.request_shutdown();
    let status = runtime_status_at(&state, false, home.path()).await.unwrap();
    assert!(status["channelNotice"].as_str().unwrap().contains("回退"));
    state.config.write().await.selected_channel_id = None;
    assert!(
        runtime_status_at(&state, false, home.path()).await.unwrap()["channelNotice"].is_null()
    );
}

async fn codex_app_version_for_status(
    state: &Arc<AppState>,
    runtime_app_path: Option<PathBuf>,
    configured_app_path: String,
) -> String {
    cached_codex_app_version(
        state,
        runtime_app_path,
        configured_app_path,
        Arc::new(|runtime_path: Option<PathBuf>, configured_path: String| {
            error_log::refresh_codex_app_version(runtime_path.as_deref(), Some(&configured_path))
                .unwrap_or_default()
        }),
    )
    .await
}

type VersionLookup = dyn Fn(Option<PathBuf>, String) -> String + Send + Sync;

async fn cached_codex_app_version(
    state: &Arc<AppState>,
    runtime_app_path: Option<PathBuf>,
    configured_app_path: String,
    lookup: Arc<VersionLookup>,
) -> String {
    let mut cache = state.codex_app_version_cache.lock().await;
    let cached = cache.get_or_insert_with(|| CodexAppVersionCache {
        runtime_app_path: runtime_app_path.clone(),
        configured_app_path: configured_app_path.clone(),
        version: String::new(),
        checked_at: None,
        generation: 0,
        refreshing: false,
    });
    if cached.runtime_app_path != runtime_app_path
        || cached.configured_app_path != configured_app_path
    {
        cached.runtime_app_path = runtime_app_path;
        cached.configured_app_path = configured_app_path;
        cached.version.clear();
        cached.checked_at = None;
        cached.generation = cached.generation.wrapping_add(1);
    }
    if !cached.refreshing
        && cached
            .checked_at
            .is_none_or(|checked| checked.elapsed() >= CODEX_APP_VERSION_CACHE_TTL)
        && !state.is_shutting_down()
    {
        cached.refreshing = true;
        tokio::spawn(refresh_codex_app_version_cache(Arc::clone(state), lookup));
    }
    cached.version.clone()
}

async fn refresh_codex_app_version_cache(state: Arc<AppState>, lookup: Arc<VersionLookup>) {
    // 一个后台任务串行探测；路径连续变化时只保留最新请求，避免慢卷扫描堆积。
    loop {
        let (runtime_path, configured_path, generation) = {
            let mut cache = state.codex_app_version_cache.lock().await;
            let Some(cached) = cache.as_mut() else { return };
            if state.is_shutting_down() {
                cached.refreshing = false;
                return;
            }
            (
                cached.runtime_app_path.clone(),
                cached.configured_app_path.clone(),
                cached.generation,
            )
        };
        let lookup = Arc::clone(&lookup);
        let shutdown_state = Arc::clone(&state);
        let version = tokio::task::spawn_blocking(move || {
            if shutdown_state.is_shutting_down() {
                return String::new();
            }
            lookup(runtime_path, configured_path)
        })
        .await
        .unwrap_or_default();
        let mut cache = state.codex_app_version_cache.lock().await;
        let Some(cached) = cache.as_mut() else { return };
        if cached.generation == generation {
            cached.version = version;
            // 未找到版本或任务失败也缓存，避免状态轮询反复扫描磁盘。
            cached.checked_at = Some(Instant::now());
            cached.refreshing = false;
            return;
        }
    }
}

fn ensure_runtime_can_start(state: &AppState) -> Result<(), String> {
    if state.is_shutting_down() {
        Err("Codey 正在退出，无法启动 Codex".to_string())
    } else {
        Ok(())
    }
}

async fn reclaim_initial_session_scan(
    state: &Arc<AppState>,
    initial_scan_task: Option<RecentSessionScanTask>,
) {
    if let Some(initial_scan_task) = initial_scan_task {
        let (initial_event_cache, _) = await_recent_session_scan(initial_scan_task).await;
        *state.recent_session_event_cache.lock().await = Some(initial_event_cache);
    }
}

async fn forward_codex_exit_to_codey_shutdown(
    exit_state: Arc<AppState>,
    codex_exit: oneshot::Receiver<CodexExit>,
    runtime_generation: u64,
) {
    forward_codex_exit_with_operations(
        exit_state,
        codex_exit,
        runtime_generation,
        #[cfg(windows)]
        Some(&crash_recovery::SystemRecovery),
        #[cfg(all(test, not(windows)))]
        None::<&crash_recovery::SystemRecovery>,
    )
    .await;
}

async fn forward_codex_exit_with_operations(
    exit_state: Arc<AppState>,
    codex_exit: oneshot::Receiver<CodexExit>,
    runtime_generation: u64,
    #[cfg(any(windows, test))] recovery: Option<&impl crash_recovery::RecoveryOperations>,
) {
    let Ok(exit) = codex_exit.await else {
        let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
            "launcher.codex_exit_watch_closed",
            json!({
                "codeyProcessId": std::process::id(),
                "runtimeGeneration": runtime_generation,
                "shutdownRequested": false,
            }),
        );
        return;
    };
    #[cfg(any(windows, test))]
    let observed_intent = *exit_state.runtime_intent.borrow();
    #[cfg(any(windows, test))]
    let observed_during_restart = exit_state.restart_in_progress.load(Ordering::Acquire);
    let _operation = loop {
        while exit_state.restart_in_progress.load(Ordering::Acquire) {
            let settled = exit_state.restart_settled.notified();
            if !exit_state.restart_in_progress.load(Ordering::Acquire) {
                break;
            }
            if exit_state.is_shutting_down() {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(250), settled).await;
        }
        let operation = exit_state.runtime_operation.lock().await;
        if !exit_state.restart_in_progress.load(Ordering::Acquire) {
            break operation;
        }
    };
    // 重启期间旧 Codex 的退出不能关闭新一代运行时；只有当前受控
    // Codex 的自然退出才联动关闭 Codey 主进程。
    let current_generation = exit_state.runtime_generation.load(Ordering::Acquire);
    let current_runtime = current_generation == runtime_generation;
    let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
        "launcher.codex_exit_observed",
        json!({
            "codeyProcessId": std::process::id(),
            "runtimeGeneration": runtime_generation,
            "currentRuntimeGeneration": current_generation,
            "exit": exit,
            "currentRuntime": current_runtime,
        }),
    );
    if !current_runtime || exit_state.is_shutting_down() {
        return;
    }
    #[cfg(any(windows, test))]
    if let Some(recovery) = recovery
        && crash_recovery::is_confirmed_windows_crash(exit)
        && !observed_during_restart
        && *exit_state.runtime_intent.borrow() == observed_intent
    {
        drop(_operation);
        crash_recovery::recover_codex_exit(
            &exit_state,
            runtime_generation,
            observed_intent,
            exit,
            recovery,
        )
        .await;
        return;
    }
    exit_state.request_shutdown();
}

async fn launch_codey_inner_locked(state: &Arc<AppState>) -> Result<Value, String> {
    launch_codey_inner_locked_for_intent(state, None)
        .await
        .map_err(|error| format!("{error:#}"))
}

fn ensure_launch_intent(state: &AppState, recovery_intent: Option<u64>) -> Result<(), String> {
    ensure_runtime_can_start(state)?;
    if recovery_intent.is_some_and(|intent| *state.runtime_intent.borrow() != intent) {
        return Err("已取消 Codex 异常退出恢复".to_string());
    }
    Ok(())
}

async fn ensure_recovery_launch_ready(
    state: &AppState,
    recovery_intent: Option<u64>,
) -> anyhow::Result<()> {
    ensure_launch_intent(state, recovery_intent).map_err(anyhow::Error::msg)?;
    #[cfg(windows)]
    if recovery_intent.is_some() {
        match crash_recovery::query_current_session().await {
            Ok(true) => {}
            Ok(false) => return Err(crash_recovery::SessionNotInteractive.into()),
            Err(error) => return Err(error.context("启动前无法确认 Windows 会话是否可交互")),
        }
    }
    ensure_launch_intent(state, recovery_intent).map_err(anyhow::Error::msg)
}

async fn launch_codey_inner_locked_for_intent(
    state: &Arc<AppState>,
    recovery_intent: Option<u64>,
) -> anyhow::Result<Value> {
    launch_codey_inner_locked_with_channel_choice(state, recovery_intent, false).await
}

async fn resolve_launch_channel_choice(
    state: &AppState,
    home: &Path,
    interactive: bool,
    recovery_intent: Option<u64>,
    prompt: impl AsyncFnOnce(&str) -> Result<Choice, String>,
) -> Result<(), String> {
    if !interactive || recovery_intent.is_some() {
        return Ok(());
    }
    let config = state.config.read().await.clone();
    let config_error = |error| format!("{}：{error:#}", super::USER_CONFIG_PARSE_ERROR_PREFIX);
    let Some(conflict) = Conflict::detect(home, &config).map_err(config_error)? else {
        return Ok(());
    };
    let choice = prompt(&conflict.description()).await?;
    if matches!(choice, Choice::Dismissed) {
        return Ok(());
    }

    let _write = state.config_write_lock.lock().await;
    let mut next = state.config.read().await.clone();
    if next.settings_revision != config.settings_revision
        || crate::channels::configured_provider_id_at(home).map_err(config_error)?
            != conflict.configured_provider_id
    {
        return Ok(());
    }
    conflict.apply(&mut next, choice);
    super::save_config_to_store(state, &next).await?;
    *state.config.write().await = next;
    Ok(())
}

async fn launch_codey_inner_locked_with_channel_choice(
    state: &Arc<AppState>,
    recovery_intent: Option<u64>,
    interactive: bool,
) -> anyhow::Result<Value> {
    ensure_launch_intent(state, recovery_intent).map_err(anyhow::Error::msg)?;
    if state.failed_runtime_start.lock().await.is_some() {
        // 确认上次启动遗留的进程已停止后，才能恢复配置或重新启动。
        stop_codey_runtime_locked(state)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    if state.runtime.lock().await.is_some() {
        return Ok(json!({"status":"already_running"}));
    }
    let launch_started = std::time::Instant::now();
    #[cfg(windows)]
    ensure_windows_codex_app_path(state)
        .await
        .map_err(anyhow::Error::msg)?;
    let resolve_app_path_ms = launch_started.elapsed().as_millis() as u64;
    stop_waiting_webhook_watcher(state).await;
    restore_previous_runtime_state(codex_home())
        .await
        .map_err(|error| anyhow::anyhow!("恢复上次 Codey 临时 Codex 配置失败：{error}"))?;
    let restore_preparation_ms = launch_started.elapsed().as_millis() as u64 - resolve_app_path_ms;
    resolve_launch_channel_choice(
        state,
        codex_home(),
        interactive,
        recovery_intent,
        channel_launch_choice::prompt,
    )
    .await
    .map_err(anyhow::Error::msg)?;
    let routes_started = std::time::Instant::now();
    prepare_routes_for_current_launch(state)
        .await
        .map_err(anyhow::Error::msg)?;
    let routes_ms = routes_started.elapsed().as_millis() as u64;
    // 已有本地清单的第三方 provider 先启动再后台同步；尚无本地清单时启动前拉取。
    super::ensure_default_route_imported(state).await;
    let defer_third_party_model_sync = {
        let current = state.config.read().await;
        has_saved_third_party_model_list(&current)
    };
    let config = sync_provider_models_for_launch(state, !defer_third_party_model_sync).await;
    let model_sync_ms = routes_started.elapsed().as_millis() as u64 - routes_ms;
    let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
        "launcher.prelaunch_timings",
        json!({
            "resolveAppPathMs": resolve_app_path_ms,
            "restorePreparationMs": restore_preparation_ms,
            "prepareRoutesMs": routes_ms,
            "modelSyncMs": model_sync_ms,
            "modelSyncDeferred": defer_third_party_model_sync,
            "totalMs": launch_started.elapsed().as_millis() as u64,
        }),
    );
    let initial_scan_task = if webhook_watcher_should_run(&config) {
        let initial_event_cache = state
            .recent_session_event_cache
            .lock()
            .await
            .take()
            .unwrap_or_default();
        Some(start_recent_session_scan(initial_event_cache))
    } else {
        None
    };
    if let Err(error) = ensure_recovery_launch_ready(state, recovery_intent).await {
        reclaim_initial_session_scan(state, initial_scan_task).await;
        return Err(error);
    }
    let handler = make_bridge_handler(state);
    let mut config = config;
    let mut started = CodeyRuntime::start(&config, handler.clone()).await;
    if let Err(error) = &started
        && error.is::<crate::model_catalog::ContextBudgetCatalogError>()
        && !config.model_context_by_provider.is_empty()
    {
        let reason = format!("{error:#}");
        match crate::context_recovery::confirm(crate::context_recovery::Purpose::Launch, &reason)
            .await
        {
            Ok(true) => {
                let _write = state.config_write_lock.lock().await;
                let mut next = state.config.read().await.clone();
                next.model_context_by_provider.clear();
                next.settings_revision = next.settings_revision.saturating_add(1);
                if let Err(error) = super::save_config_to_store(state, &next).await {
                    reclaim_initial_session_scan(state, initial_scan_task).await;
                    return Err(anyhow::Error::msg(error));
                }
                *state.config.write().await = next.clone();
                config = next;
                drop(_write);
                error_log::record_failure(
                    "context_recovery",
                    "restore_default_context_budgets",
                    reason,
                    json!({}),
                );
                if let Err(error) = ensure_recovery_launch_ready(state, recovery_intent).await {
                    reclaim_initial_session_scan(state, initial_scan_task).await;
                    return Err(error);
                }
                started = CodeyRuntime::start(&config, handler).await;
            }
            Ok(false) => {}
            Err(error) => eprintln!("预算恢复确认失败，已保留预算：{error}"),
        }
    }
    let (runtime, codex_exit) = match started {
        Ok(started) => started,
        Err(error) => {
            reclaim_initial_session_scan(state, initial_scan_task).await;
            *state.failed_runtime_start.lock().await =
                crate::launcher::PendingRuntimeCleanup::from_error(&error);
            return Err(error);
        }
    };
    if ensure_launch_intent(state, recovery_intent).is_err() {
        let stop_error = runtime.stop().await.err();
        if stop_error.is_some() {
            *state.runtime.lock().await = Some(Arc::new(runtime));
        }
        reclaim_initial_session_scan(state, initial_scan_task).await;
        return Err(anyhow::Error::msg(stop_error.map_or_else(
            || "已取消本次 Codex 启动".to_string(),
            |error| format!("取消启动时停止刚启动的 Codex 失败：{error}"),
        )));
    }
    *state.runtime.lock().await = Some(Arc::new(runtime));
    let runtime_generation = state.runtime_generation.fetch_add(1, Ordering::AcqRel) + 1;
    super::sync_wechat_claw_service(state).await;
    if let Some(initial_scan_task) = initial_scan_task {
        start_waiting_webhook_watcher(state, initial_scan_task).await;
    }
    let exit_state = Arc::clone(state);
    tokio::spawn(forward_codex_exit_to_codey_shutdown(
        exit_state,
        codex_exit,
        runtime_generation,
    ));
    *state.startup_error.write().await = None;
    super::config_apply::confirm_launch(state, &config).await;
    if defer_third_party_model_sync {
        spawn_background_startup_model_sync(Arc::clone(state), runtime_generation);
    }
    Ok(json!({"status":"running"}))
}

pub(super) async fn launch_codey_inner(state: &Arc<AppState>) -> Result<Value, String> {
    ensure_runtime_can_start(state)?;
    let _operation = state.runtime_operation.lock().await;
    ensure_runtime_can_start(state)?;
    launch_codey_inner_locked_with_channel_choice(state, None, true)
        .await
        .map_err(|error| format!("{error:#}"))
}

pub async fn launch_codey_runtime(state: &Arc<AppState>) -> Result<Value, String> {
    let result = launch_codey_inner(state).await;
    *state.startup_error.write().await = result.as_ref().err().cloned();
    if let Err(error) = &result {
        error_log::record_failure_with_metadata(
            "runtime_start_failed",
            "launch_codey_runtime",
            error.clone(),
            error_log::FailureMetadata {
                stage: Some("startup.runtime".to_string()),
                recoverable: Some(false),
            },
            runtime_start_failure_context(state, false, error).await,
        );
    }
    result
}

async fn runtime_start_failure_context(state: &Arc<AppState>, restart: bool, error: &str) -> Value {
    let config = state.config.read().await;
    json!({
        "restart": restart,
        "errorClass": classify_runtime_start_error(error),
        "codexHome": codex_home().to_string_lossy(),
        "codeyConfigPath": state.store.path().to_string_lossy(),
        "configuredCodexAppPath": config.codex_app_path.as_str(),
        "currentProviderId": config.current_provider_id(),
        "currentProviderOfficial": config
            .current_provider_snapshot
            .as_ref()
            .map(|snapshot| snapshot.uses_official_account_auth),
        "currentProviderIsThirdParty": config.current_provider_is_third_party(),
        "officialAccountAvailable": config.official_account_available_this_launch,
        "officialAccountStatus": config.official_account_status_this_launch,
        "credentialsIncluded": false,
    })
}

fn classify_runtime_start_error(error: &str) -> &'static str {
    if error.starts_with(super::USER_CONFIG_PARSE_ERROR_PREFIX)
        || error.contains("解析 Codex 用户配置失败")
    {
        "user_config_invalid"
    } else if error.contains("认证诊断：") || error.contains("没有可用的官方账号登录")
    {
        "official_auth_unavailable"
    } else if error.contains("Codex App") || error.contains("codex.exe") {
        "codex_app_unavailable"
    } else if error.contains("Provider") || error.contains("线路") {
        "provider_route_invalid"
    } else {
        "runtime_start_failed"
    }
}

pub async fn schedule_restart_codey_runtime(state: &Arc<AppState>) -> Result<Value, String> {
    let mut restart_task = state.restart_task.lock().await;
    ensure_runtime_can_start(state)?;
    if state.restart_in_progress.swap(true, Ordering::AcqRel) {
        return Ok(json!({"status":"already_restarting"}));
    }

    state.cancel_pending_runtime_recovery();
    let (cancel, cancel_rx) = oneshot::channel();
    let restart_state = Arc::clone(state);
    let task = tokio::spawn(async move {
        let _restart_guard = RestartInProgressGuard {
            state: Arc::clone(&restart_state),
        };
        run_scheduled_restart(restart_state, cancel_rx).await;
    });
    *restart_task = Some(ScheduledRestart { cancel, task });

    Ok(json!({"status":"restarting"}))
}

async fn run_scheduled_restart(restart_state: Arc<AppState>, mut cancel: oneshot::Receiver<()>) {
    tokio::select! {
        // The request originates inside the Codex renderer. Let the bridge
        // deliver its response before stopping the renderer that owns it.
        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        _ = &mut cancel => return,
    }
    if restart_state.is_shutting_down() {
        return;
    }

    #[cfg(test)]
    restart_state.restart_operation_pending.notify_one();
    let _operation = tokio::select! {
        operation = restart_state.runtime_operation.lock() => operation,
        _ = &mut cancel => return,
    };
    if restart_state.is_shutting_down() {
        return;
    }

    if let Err(error) = stop_codey_runtime_locked(&restart_state).await {
        error_log::record_failure(
            "runtime_restart_failed",
            "stop_runtime_for_restart",
            error.clone(),
            json!({}),
        );
        *restart_state.startup_error.write().await = Some(error);
        return;
    }
    restart_state
        .runtime_generation
        .fetch_add(1, Ordering::AcqRel);
    if restart_state.is_shutting_down() {
        return;
    }

    let launch = launch_codey_inner_locked(&restart_state).await;
    *restart_state.startup_error.write().await = launch.as_ref().err().cloned();
    let Err(error) = launch else {
        return;
    };
    error_log::record_failure_with_metadata(
        "runtime_restart_failed",
        "launch_runtime_after_restart",
        error.clone(),
        error_log::FailureMetadata {
            stage: Some("startup.runtime".to_string()),
            recoverable: Some(false),
        },
        runtime_start_failure_context(&restart_state, true, &error).await,
    );
    eprintln!("Codey 自动重启 Codex 失败：{error}");
    restart_state.request_shutdown_with_reason(super::AppShutdownReason::RuntimeRestartFailed);
}

async fn stop_codey_runtime_locked(state: &Arc<AppState>) -> Result<Value, String> {
    super::stop_wechat_claw_service(state).await;
    stop_waiting_webhook_watcher(state).await;
    let cleaned_failed_start =
        cleanup_pending_runtime_start_with(state, |pending| async move { pending.stop().await })
            .await?;
    let runtime = state.runtime.lock().await.take();
    if let Some(runtime) = runtime {
        if let Err(error) = runtime.stop().await {
            *state.runtime.lock().await = Some(runtime);
            return Err(format!("{error:#}"));
        }
    } else if !cleaned_failed_start {
        restore_previous_runtime_state(codex_home())
            .await
            .map_err(|error| error.to_string())?;
    }
    *state.startup_error.write().await = None;
    Ok(json!({"status":"stopped"}))
}

pub(crate) async fn cleanup_pending_runtime_start_with<F>(
    state: &Arc<AppState>,
    stop: impl FnOnce(Arc<crate::launcher::PendingRuntimeCleanup>) -> F,
) -> Result<bool, String>
where
    F: std::future::Future<Output = anyhow::Result<()>>,
{
    let pending = state.failed_runtime_start.lock().await.clone();
    let cleaned_failed_start = pending.is_some();
    if let Some(pending) = pending {
        stop(pending).await.map_err(|error| format!("{error:#}"))?;
        state.failed_runtime_start.lock().await.take();
    }
    Ok(cleaned_failed_start)
}

pub async fn stop_codey_runtime(state: &Arc<AppState>) -> Result<Value, String> {
    begin_shutdown(state).await;
    let _operation = state.runtime_operation.lock().await;
    stop_codey_runtime_locked(state).await
}

pub async fn begin_shutdown(state: &Arc<AppState>) {
    state.shutting_down.store(true, Ordering::Release);
    state.cancel_pending_runtime_recovery();
    let restart = state.restart_task.lock().await.take();
    if let Some(ScheduledRestart { cancel, task }) = restart {
        let _ = cancel.send(());
        if let Err(error) = task.await {
            error_log::record_failure(
                "runtime_restart_failed",
                "cancel_runtime_restart_during_shutdown",
                error.to_string(),
                json!({}),
            );
        }
    }
    state.restart_in_progress.store(false, Ordering::Release);
}

pub async fn codey_router_session_diagnosis(state: &Arc<AppState>) -> Result<Value, String> {
    let home = codex_home().to_path_buf();
    let diagnosis =
        tokio::task::spawn_blocking(move || crate::codey_router_session_migrate::diagnose(&home))
            .await
            .map_err(|error| format!("诊断历史会话的任务异常退出：{error}"))?
            .map_err(|error| format!("诊断历史会话失败：{error:#}"))?;
    let last_migration = state.codey_router_migrate_report.write().await.take();
    Ok(json!({
        "affectedSessionCount": diagnosis.affected_session_count,
        "sessionIds": diagnosis.session_ids,
        "targetProviders": diagnosis.target_providers,
        "lastMigration": last_migration,
    }))
}

pub async fn schedule_migrate_codey_router_sessions(
    state: &Arc<AppState>,
    target_provider: String,
) -> Result<Value, String> {
    let home = codex_home().to_path_buf();
    let target_for_check = target_provider.clone();
    if let Some(report) = tokio::task::spawn_blocking(move || {
        crate::codey_router_session_migrate::refuse_invalid_target(&home, &target_for_check)
    })
    .await
    .map_err(|error| format!("校验迁移目标的任务异常退出：{error}"))?
    {
        return Err(report.message);
    }

    schedule_migration(state, Migration::Router(target_provider)).await
}

enum Migration {
    Router(String),
    Session(Request),
}

pub(super) async fn schedule_session_provider_migrate(
    state: &Arc<AppState>,
    request: Request,
) -> Result<Value, String> {
    if state.restart_in_progress.load(Ordering::Acquire) {
        return Ok(json!({"status":"already_restarting"}));
    }
    let request =
        tokio::task::spawn_blocking(move || request.preflight(codex_home()).map(|()| request))
            .await
            .map_err(|_| "校验会话迁移的任务异常退出")?
            .map_err(|error| error.to_string())?;
    schedule_migration(state, Migration::Session(request)).await
}

async fn schedule_migration(state: &Arc<AppState>, migration: Migration) -> Result<Value, String> {
    let mut restart_task = state.restart_task.lock().await;
    ensure_runtime_can_start(state)?;
    if state.restart_in_progress.swap(true, Ordering::AcqRel) {
        return Ok(json!({"status":"already_restarting"}));
    }

    state.cancel_pending_runtime_recovery();
    let (cancel, cancel_rx) = oneshot::channel();
    let restart_state = Arc::clone(state);
    let task = tokio::spawn(async move {
        let _restart_guard = RestartInProgressGuard {
            state: Arc::clone(&restart_state),
        };
        run_scheduled_migrate(restart_state, migration, cancel_rx).await;
    });
    *restart_task = Some(ScheduledRestart { cancel, task });
    Ok(json!({"status":"migrating"}))
}

async fn run_scheduled_migrate(
    restart_state: Arc<AppState>,
    migration: Migration,
    mut cancel: oneshot::Receiver<()>,
) {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        _ = &mut cancel => return,
    }
    if restart_state.is_shutting_down() {
        return;
    }

    #[cfg(test)]
    restart_state.restart_operation_pending.notify_one();
    let _operation = tokio::select! {
        operation = restart_state.runtime_operation.lock() => operation,
        _ = &mut cancel => return,
    };
    if restart_state.is_shutting_down() {
        return;
    }

    finish_migration(
        &restart_state,
        migration,
        codex_home().to_path_buf(),
        stop_codey_runtime_locked(&restart_state).await,
        launch_codey_inner_locked(&restart_state),
    )
    .await;
}

async fn finish_migration(
    restart_state: &Arc<AppState>,
    migration: Migration,
    home: PathBuf,
    stopped: Result<Value, String>,
    launch: impl Future<Output = Result<Value, String>>,
) {
    if let Err(error) = stopped {
        error_log::record_failure(
            match migration {
                Migration::Router(_) => "codey_router_session_migrate_failed",
                Migration::Session(_) => "session_provider_migrate_failed",
            },
            "stop_runtime_for_migrate",
            error.clone(),
            json!({}),
        );
        *restart_state.startup_error.write().await = Some(error.clone());
        match migration {
            Migration::Session(request) => {
                *restart_state.session_provider_migrate_report.write().await =
                    Some(request.report(
                        "refused",
                        &format!("无法停止 Codex，已拒绝迁移：{error}"),
                        None,
                    ));
            }
            Migration::Router(target_provider) => {
                *restart_state.codey_router_migrate_report.write().await =
                    Some(crate::codey_router_session_migrate::MigrateReport {
                        status: crate::codey_router_session_migrate::MigrateStatus::Refused,
                        message: format!("无法停止 Codex，已拒绝迁移：{error}"),
                        target_provider,
                        backup_dir: None,
                        migrated_session_count: 0,
                        unprocessed: Vec::new(),
                    });
            }
        }
        return;
    }

    match migration {
        Migration::Router(target_provider) => {
            let migrate_target = target_provider.clone();
            let report = match tokio::task::spawn_blocking(move || {
                crate::codey_router_session_migrate::migrate(&home, &migrate_target, false)
            })
            .await
            {
                Ok(Ok(report)) => report,
                Ok(Err(error)) => crate::codey_router_session_migrate::MigrateReport {
                    status: crate::codey_router_session_migrate::MigrateStatus::Failed,
                    message: format!("迁移失败：{error:#}"),
                    target_provider: target_provider.clone(),
                    backup_dir: None,
                    migrated_session_count: 0,
                    unprocessed: Vec::new(),
                },
                Err(error) => crate::codey_router_session_migrate::MigrateReport {
                    status: crate::codey_router_session_migrate::MigrateStatus::Failed,
                    message: format!("迁移任务异常退出：{error}"),
                    target_provider: target_provider.clone(),
                    backup_dir: None,
                    migrated_session_count: 0,
                    unprocessed: Vec::new(),
                },
            };
            *restart_state.codey_router_migrate_report.write().await = Some(report);
        }
        Migration::Session(request) => {
            let worker = request.clone();
            let report = match tokio::task::spawn_blocking(move || worker.migrate(&home)).await {
                Ok(Ok(report)) => report,
                Ok(Err(error)) => request.report("failed", &format!("迁移失败：{error}"), None),
                Err(_) => request.report("failed", "迁移任务异常退出", None),
            };
            if report["status"] != "migrated" {
                error_log::record_failure(
                    "session_provider_migrate_failed",
                    "migrate_session_provider",
                    report["message"].as_str().unwrap_or("迁移失败"),
                    json!({}),
                );
            }
            *restart_state.session_provider_migrate_report.write().await = Some(report);
        }
    }

    restart_state
        .runtime_generation
        .fetch_add(1, Ordering::AcqRel);
    if restart_state.is_shutting_down() {
        return;
    }

    let launch = launch.await;
    *restart_state.startup_error.write().await = launch.as_ref().err().cloned();
    let Err(error) = launch else {
        return;
    };
    error_log::record_failure_with_metadata(
        "runtime_restart_failed",
        "launch_runtime_after_migrate",
        error.clone(),
        error_log::FailureMetadata {
            stage: Some("startup.runtime".to_string()),
            recoverable: Some(false),
        },
        runtime_start_failure_context(restart_state, true, &error).await,
    );
    eprintln!("Codey 迁移后重新拉起 Codex 失败：{error}");
    restart_state.request_shutdown();
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::Ordering};
    use std::time::Duration;

    use tokio::sync::oneshot;

    use super::{
        Choice, CodexExit, classify_runtime_start_error, forward_codex_exit_to_codey_shutdown,
        resolve_launch_channel_choice, runtime_feature_status_value, runtime_start_failure_context,
    };
    use crate::commands::{AppShutdownReason, AppState};
    use crate::config::{CodeyConfig, ConfigStore};

    #[tokio::test]
    async fn session_provider_migration_reopens_only_after_successful_stop_and_reports_once() {
        for outcome in ["stop", "refused", "failed", "migrated"] {
            let (home, request, db) = crate::session_provider_migrate::tests::fixture();
            let state = Arc::new(AppState::with_store(ConfigStore::new(
                home.path().join("config.json"),
            )));
            request.preflight(home.path()).unwrap();
            match outcome {
                "refused" => db
                    .execute_batch("UPDATE threads SET history_mode='legacy'")
                    .unwrap(),
                "failed" => std::fs::write(home.path().join("backups_state"), "").unwrap(),
                _ => {}
            }
            let mut launched = false;
            let stopped = if outcome == "stop" {
                Err("停止失败".to_string())
            } else {
                Ok(serde_json::Value::Null)
            };
            super::finish_migration(
                &state,
                super::Migration::Session(request),
                home.path().to_owned(),
                stopped,
                async {
                    launched = true;
                    Ok(serde_json::Value::Null)
                },
            )
            .await;
            assert_eq!(launched, outcome != "stop");
            let count: i64 = db
                .query_row(
                    "SELECT COUNT(*) FROM threads WHERE model_provider='openai'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(count, i64::from(outcome == "migrated"));
            let take =
                || state.session_bridge_request("/session/provider/result", serde_json::json!({}));
            let report = take().await.unwrap();
            assert_eq!(
                report["result"]["status"],
                if outcome == "stop" {
                    "refused"
                } else {
                    outcome
                }
            );
            assert_eq!(
                take().await.unwrap(),
                serde_json::json!({"status":"ok","result":null})
            );
        }
    }

    fn channel_choice_fixture() -> (tempfile::TempDir, AppState) {
        let (home, mut config) = crate::channels::tests::fixture();
        config.selected_channel_id = Some("provider:b.dot".into());
        config.settings_revision = 5;
        let store = ConfigStore::new(home.path().join("codey/config.json"));
        store.save(&config).unwrap();
        let state = AppState::with_store(store);
        (home, state)
    }

    #[tokio::test]
    async fn runtime_status_keeps_one_launch_id_per_codey_process() {
        let first = super::runtime_status(&Arc::new(AppState::default()))
            .await
            .unwrap()["codeyLaunchId"]
            .clone();
        assert!(
            first
                .as_str()
                .unwrap()
                .starts_with(&format!("{}-", std::process::id()))
        );
        assert_eq!(
            super::runtime_status(&Arc::new(AppState::default()))
                .await
                .unwrap()["codeyLaunchId"],
            first
        );
    }

    #[tokio::test]
    async fn cold_launch_channel_choice_persists_explicit_choices_and_preserves_user_files() {
        for (choice, selected, baseline, revision) in [
            (Choice::FollowConfig, None, None, 6),
            (Choice::KeepChannel, Some("provider:b.dot"), Some("a"), 6),
            (Choice::Dismissed, Some("provider:b.dot"), None, 5),
        ] {
            let (home, state) = channel_choice_fixture();
            let user_files = [
                home.path().join("config.toml"),
                home.path().join("auth.json"),
            ];
            let before = user_files
                .each_ref()
                .map(|path| std::fs::read(path).unwrap());
            #[cfg(unix)]
            for path in &user_files {
                let mut permissions = std::fs::metadata(path).unwrap().permissions();
                permissions.set_readonly(true);
                std::fs::set_permissions(path, permissions).unwrap();
            }
            let saved_before = std::fs::read(state.store.path()).unwrap();
            let legacy: serde_json::Value = serde_json::from_slice(&saved_before).unwrap();
            assert!(legacy.get("selectedChannelConfigProviderId").is_none());

            resolve_launch_channel_choice(&state, home.path(), true, None, async |message| {
                assert!(message.contains("Codex 配置中的服务提供商：a"));
                assert!(message.contains("Codey 当前渠道：B"));
                Ok(choice)
            })
            .await
            .unwrap();

            for config in [
                state.config.read().await.clone(),
                state.store.load().unwrap(),
            ] {
                assert_eq!(config.selected_channel_id.as_deref(), selected);
                assert_eq!(
                    config.selected_channel_config_provider_id.as_deref(),
                    baseline
                );
                assert_eq!(config.settings_revision, revision);
                let effective =
                    crate::codex_provider::current_provider_id_for_config(home.path(), &config)
                        .unwrap();
                assert_eq!(effective, if selected.is_some() { "b.dot" } else { "a" });
            }
            let saved = std::fs::read(state.store.path()).unwrap();
            let stored: serde_json::Value = serde_json::from_slice(&saved).unwrap();
            assert_eq!(
                stored
                    .get("selectedChannelConfigProviderId")
                    .and_then(|value| value.as_str()),
                baseline
            );
            let should_prompt_again = revision == 5;
            if should_prompt_again {
                assert_eq!(saved, saved_before);
            }
            let prompted_again = std::cell::Cell::new(false);
            resolve_launch_channel_choice(&state, home.path(), true, None, async |_| {
                prompted_again.set(true);
                Ok(Choice::Dismissed)
            })
            .await
            .unwrap();
            assert_eq!(prompted_again.get(), should_prompt_again);
            assert_eq!(
                user_files
                    .each_ref()
                    .map(|path| std::fs::read(path).unwrap()),
                before
            );
        }
    }

    #[tokio::test]
    async fn channel_choice_skips_unavailable_or_matching_channels_restart_and_recovery() {
        for (selected, baseline, interactive, recovery_intent) in [
            (None, None, true, None),
            (Some("provider:removed"), None, true, None),
            (Some("provider:a"), None, true, None),
            (Some("provider:b.dot"), Some("a"), true, None),
            (Some("provider:b.dot"), None, false, None),
            (Some("provider:b.dot"), None, true, Some(1)),
        ] {
            let (home, state) = channel_choice_fixture();
            {
                let mut config = state.config.write().await;
                config.selected_channel_id = selected.map(str::to_string);
                config.selected_channel_config_provider_id = baseline.map(str::to_string);
                state.store.save(&config).unwrap();
            }
            let before = std::fs::read(state.store.path()).unwrap();
            resolve_launch_channel_choice(
                &state,
                home.path(),
                interactive,
                recovery_intent,
                async |_| panic!("出现了意外的渠道选择提示"),
            )
            .await
            .unwrap();
            assert_eq!(state.config.read().await.settings_revision, 5);
            assert_eq!(std::fs::read(state.store.path()).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn cold_launch_channel_choice_discards_answer_after_revision_changes() {
        let (home, state) = channel_choice_fixture();
        resolve_launch_channel_choice(&state, home.path(), true, None, async |_| {
            let _write = state.config_write_lock.try_lock().unwrap();
            let mut config = state.config.write().await;
            config.selected_channel_id = Some("provider:a".into());
            config.selected_channel_config_provider_id = Some("a".into());
            config.settings_revision = 6;
            state.store.save(&config).unwrap();
            Ok(Choice::FollowConfig)
        })
        .await
        .unwrap();
        for config in [
            state.config.read().await.clone(),
            state.store.load().unwrap(),
        ] {
            assert_eq!(config.selected_channel_id.as_deref(), Some("provider:a"));
            assert_eq!(
                config.selected_channel_config_provider_id.as_deref(),
                Some("a")
            );
            assert_eq!(config.settings_revision, 6);
        }
    }

    #[tokio::test]
    async fn cold_launch_channel_choice_uses_and_rechecks_active_profile_provider() {
        let (home, state) = channel_choice_fixture();
        let path = home.path().join("config.toml");
        let original = std::fs::read_to_string(&path).unwrap();
        let original = original.replacen("model_provider = \"a\"", "model_provider = \"b.dot\"", 1);
        std::fs::write(
            &path,
            format!("profile = \"work\"\n{original}\n[profiles.work]\nmodel_provider = \"a\"\n"),
        )
        .unwrap();
        let before = std::fs::read(state.store.path()).unwrap();
        let changed = format!(
            "profile = \"work\"\n{original}\n[profiles.work]\nmodel_provider = \"b.dot\"\n"
        );
        resolve_launch_channel_choice(&state, home.path(), true, None, async |message| {
            assert!(message.contains("Codex 配置中的服务提供商：a"));
            std::fs::write(&path, &changed).unwrap();
            Ok(Choice::FollowConfig)
        })
        .await
        .unwrap();
        assert_eq!(state.config.read().await.settings_revision, 5);
        assert_eq!(std::fs::read(state.store.path()).unwrap(), before);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[tokio::test]
    async fn cold_launch_channel_choice_keeps_channel_on_platform_without_dialog() {
        let (home, state) = channel_choice_fixture();
        let before = std::fs::read(state.store.path()).unwrap();
        resolve_launch_channel_choice(
            &state,
            home.path(),
            true,
            None,
            crate::channel_launch_choice::prompt,
        )
        .await
        .unwrap();
        assert_eq!(state.config.read().await.settings_revision, 5);
        assert_eq!(std::fs::read(state.store.path()).unwrap(), before);
    }

    #[test]
    fn runtime_feature_status_has_a_stable_public_json_contract() {
        assert_eq!(
            runtime_feature_status_value(true, false, 2),
            serde_json::json!({
                "fastContextToolsActive": true,
                "subagentOptimizationActive": false,
                "notificationChannelsActive": true,
                "activeNotificationChannelCount": 2,
            })
        );
        assert_eq!(
            runtime_feature_status_value(false, true, 0)["notificationChannelsActive"],
            serde_json::Value::Bool(false)
        );
    }

    #[tokio::test]
    async fn runtime_start_failure_context_is_complete_and_does_not_include_credentials() {
        let state = Arc::new(AppState::default());
        let mut config = CodeyConfig::default();
        config.attach_current_provider_snapshot(
            crate::model_ownership::CurrentProviderSnapshot::from_parts(
                "relay",
                "https://relay.example/v1",
                "responses",
                false,
            ),
        );
        *state.config.write().await = config;

        let context = runtime_start_failure_context(
            &state,
            true,
            "当前 Codex 没有可用的官方账号登录。认证诊断：not logged in",
        )
        .await;
        let serialized = serde_json::to_string(&context).unwrap();

        assert_eq!(context["restart"], true);
        assert_eq!(context["errorClass"], "official_auth_unavailable");
        assert_eq!(context["currentProviderId"], "relay");
        assert_eq!(context["currentProviderIsThirdParty"], true);
        assert_eq!(context["credentialsIncluded"], false);
        assert!(context["codexHome"].is_string());
        assert!(context["codeyConfigPath"].is_string());
        assert!(!serialized.contains("sk-private-runtime-key"));
        assert!(!serialized.contains("relay.example"));
    }

    #[test]
    fn runtime_start_error_classification_is_stable() {
        assert_eq!(
            classify_runtime_start_error("没有可用的官方账号登录"),
            "official_auth_unavailable"
        );
        assert_eq!(
            classify_runtime_start_error("找不到 Codex App"),
            "codex_app_unavailable"
        );
        assert_eq!(
            classify_runtime_start_error("线路配置无效"),
            "provider_route_invalid"
        );
        assert_eq!(
            classify_runtime_start_error("Provider 配置无效"),
            "provider_route_invalid"
        );
        assert_eq!(classify_runtime_start_error("boom"), "runtime_start_failed");
    }

    #[tokio::test]
    async fn current_codex_exit_requests_codey_shutdown() {
        let state = Arc::new(AppState::default());
        state.runtime_generation.store(7, Ordering::Release);
        let (exit_tx, exit_rx) = oneshot::channel();
        let watcher = tokio::spawn(forward_codex_exit_to_codey_shutdown(
            Arc::clone(&state),
            exit_rx,
            7,
        ));

        exit_tx
            .send(CodexExit {
                platform: std::env::consts::OS,
                exit_code: Some(0),
            })
            .expect("signal Codex exit");
        let reason = tokio::time::timeout(Duration::from_secs(1), state.wait_for_shutdown())
            .await
            .expect("Codey shutdown was not requested after Codex exited");
        watcher.await.expect("Codex exit forwarding task failed");

        assert_eq!(reason, AppShutdownReason::CodexExited);
        assert!(state.is_shutting_down());
    }

    #[tokio::test]
    async fn stale_codex_exit_does_not_shutdown_a_new_runtime_generation() {
        let state = Arc::new(AppState::default());
        state.runtime_generation.store(8, Ordering::Release);
        let (exit_tx, exit_rx) = oneshot::channel();
        let watcher = tokio::spawn(forward_codex_exit_to_codey_shutdown(
            Arc::clone(&state),
            exit_rx,
            7,
        ));

        exit_tx
            .send(CodexExit {
                platform: std::env::consts::OS,
                exit_code: Some(0),
            })
            .expect("signal stale Codex exit");
        watcher.await.expect("Codex exit forwarding task failed");

        assert!(!state.is_shutting_down());
        assert!(
            tokio::time::timeout(Duration::from_millis(25), state.wait_for_shutdown())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn closed_codex_exit_watch_does_not_request_shutdown() {
        let state = Arc::new(AppState::default());
        state.runtime_generation.store(7, Ordering::Release);
        let (exit_tx, exit_rx) = oneshot::channel();
        drop(exit_tx);

        forward_codex_exit_to_codey_shutdown(Arc::clone(&state), exit_rx, 7).await;

        assert!(!state.is_shutting_down());
        assert!(
            tokio::time::timeout(Duration::from_secs(1), state.wait_for_shutdown())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn runtime_restart_failure_keeps_its_shutdown_reason() {
        let state = Arc::new(AppState::default());
        state.request_shutdown_with_reason(AppShutdownReason::RuntimeRestartFailed);
        // A late natural-exit notification must not replace the failure cause.
        state.request_shutdown();
        assert_eq!(
            state.wait_for_shutdown().await,
            AppShutdownReason::RuntimeRestartFailed
        );
        assert!(state.is_shutting_down());
    }
}

#[cfg(test)]
mod version_cache_tests;

#[tokio::test]
async fn channels_runtime_status_ignores_malformed_official_login_for_provider() {
    let (home, config) = crate::channels::tests::selected_fixture();
    std::fs::write(home.path().join("auth.json"), "{half-written").unwrap();
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(home.path().join("codey.json")),
        config: tokio::sync::RwLock::new(config),
        ..AppState::default()
    });
    state.request_shutdown();
    let status = runtime_status_at(&state, false, home.path()).await.unwrap();
    assert_eq!(status["activeProviderId"], "b.dot");
    assert!(status["channelNotice"].is_null());
}
