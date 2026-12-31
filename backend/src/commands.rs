use std::collections::{BTreeMap, HashMap};
#[cfg(all(test, windows))]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex as BlockingMutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

mod channels;
mod config_apply;
mod config_repair;
mod extensions;
mod models;
mod official_accounts;
mod plugins;
mod prompt_optimization;
mod runtime;
mod storage_cleanup;
mod webhooks;
mod wechat_claw;

#[cfg(windows)]
use codey_runtime_core::app_paths::{build_codex_executable, normalize_codex_app_path_checked};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, RwLock, oneshot, watch};

#[cfg(test)]
use models::{
    config_with_current_provider_models, preserve_selected_third_party_models,
    preserve_selected_third_party_models_except, provider_route_requires_restart,
    should_refresh_model_catalog, startup_model_sync_models_or_fallback, sync_provider_state_with,
    validate_deleted_third_party_models, validate_manual_model_selection,
};
use models::{
    current_model_state_async, has_saved_third_party_model_list,
    native_web_search_capability_requires_restart, official_route_snapshots,
    remote_compaction_transport_requires_restart, runtime_supports_current_routes_for_hot_reload,
    spawn_background_startup_model_sync, sync_current_third_party_provider_state,
    sync_provider_models_for_launch, websocket_transport_requires_restart,
};
pub use models::{
    fetch_route_models, save_default_model, save_official_route_models, save_selected_models,
    sync_current_provider_command,
};
pub(crate) use models::{native_subagent_model_state, renderer_model_catalog_value};
use plugins::{plugin_marketplace_status, repair_plugin_marketplace};
use prompt_optimization::{
    fetch_prompt_optimization_models_command, optimize_prompt_command,
    test_prompt_optimization_command,
};
#[cfg(all(test, unix))]
pub(crate) use runtime::cleanup_pending_runtime_start_with;
use runtime::runtime_status_with_options;
#[cfg(test)]
use runtime::{begin_shutdown, launch_codey_inner};
pub use runtime::{
    codey_router_session_diagnosis, launch_codey_runtime, runtime_status,
    schedule_migrate_codey_router_sessions, schedule_restart_codey_runtime, stop_codey_runtime,
};
use webhooks::{
    WaitingLedgerState, initial_waiting_notifications, sync_waiting_webhook_watcher,
    test_notification_channel,
};
use wechat_claw::{
    WechatClawLoginState, WechatClawSessionGuard, WechatClawSyncHandle,
    pause_wechat_claw_notification_channel, poll_wechat_claw_login,
    refresh_wechat_claw_channel_context, start_wechat_claw_login, stop_wechat_claw_service,
    sync_wechat_claw_service, wechat_claw_login_http_client,
    wechat_claw_notification_cooldown_remaining,
};

use crate::account_usage;
use crate::cdp;
use crate::codex_config::{
    FastContextToolsStatus, codex_home, fast_context_tools_status, reconcile_runtime_subagent_roles,
};
use crate::codex_provider;
use crate::codex_provider::OfficialAccountProfileStatus;
use crate::config::{
    CodeyConfig, ConfigStore, LaunchOfficialAccountStatus, PromptOptimizationConfig,
    SUBAGENT_ROLE_DEFAULT, SUBAGENT_ROLE_IDS, SubagentRoleConfig,
};
use crate::error_log;
#[cfg(windows)]
use crate::launcher::{CODEX_APP_NOT_FOUND_ERROR, CODEX_APP_PATH_INVALID_ERROR};
use crate::launcher::{CodeyRuntime, RuntimeModelConfig, RuntimeSubagentConfig};
use crate::message_delete::delete_messages_persistently;
use crate::model_catalog;
use crate::model_id;
use crate::notifications::NotificationChannelConfig;
use crate::pending_approval;
use crate::route_request_log::RouteRequestLogQuery;
use crate::session_delete;
use crate::session_metadata;
use crate::session_transfer;
use crate::subagent_policy;

const STARTUP_PROVIDER_MODEL_SYNC_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VISIBLE_SESSION_TIMESTAMPS: usize = 200;

pub struct AppState {
    pub store: ConfigStore,
    pub config: RwLock<CodeyConfig>,
    config_write_lock: Mutex<()>,
    config_apply: BlockingMutex<config_apply::ApplyQueue>,
    runtime_handle: Option<tokio::runtime::Handle>,
    #[cfg(test)]
    slow_apply_test: slow_apply_tests::TestHooks,
    provider_model_sync_lock: Mutex<()>,
    http_client: tokio::sync::OnceCell<crate::system_proxy_client::SystemProxyClient>,
    #[cfg(test)]
    pub webhook_http_client_override: Option<reqwest::Client>,
    #[cfg(test)]
    notification_codex_home: Option<PathBuf>,
    #[cfg(test)]
    stats_codex_home: Option<PathBuf>,
    #[cfg(test)]
    notification_watcher_failure: AtomicBool,
    #[cfg(test)]
    notification_watcher_started: Notify,
    wechat_claw_login_http_client: crate::system_proxy_client::SystemProxyClient,
    account_usage_cache: Mutex<account_usage::AccountUsageCache>,
    official_account_lock: Mutex<()>,
    official_account_logins: Mutex<crate::official_accounts::oauth::LoginSessions>,
    official_account_usage: Mutex<crate::official_accounts::usage::UsageState>,
    pub runtime: Mutex<Option<Arc<CodeyRuntime>>>,
    pub(crate) failed_runtime_start: Mutex<Option<Arc<crate::launcher::PendingRuntimeCleanup>>>,
    runtime_operation: Mutex<()>,
    model_delivery_lock: Mutex<()>,
    pub startup_error: RwLock<Option<String>>,
    codex_app_version_cache: Mutex<Option<runtime::CodexAppVersionCache>>,
    restart_in_progress: AtomicBool,
    shutting_down: AtomicBool,
    restart_task: Mutex<Option<ScheduledRestart>>,
    runtime_generation: AtomicU64,
    runtime_intent: watch::Sender<u64>,
    #[cfg(any(windows, test))]
    codex_crash_recovery: Mutex<runtime::CrashRecoveryBudget>,
    session_titles: RwLock<HashMap<String, String>>,
    session_metadata_cache: BlockingMutex<session_metadata::SessionMetadataCache>,
    completion_probe_cache: BlockingMutex<pending_approval::RecentSessionEventCache>,
    notification_title_cache: BlockingMutex<webhooks::NotificationTitleCache>,
    notification_title_query: Arc<tokio::sync::Semaphore>,
    #[cfg(test)]
    session_metadata_cache_contended: Notify,
    persisted_waiting_notifications: Mutex<WaitingLedgerState>,
    notification_waiting_snapshot: RwLock<webhooks::WaitingNotificationSnapshot>,
    notification_outbox: tokio::sync::OnceCell<crate::notifications::outbox::Outbox>,
    notification_delivery_wake: Notify,
    notification_delivery_stop: watch::Sender<bool>,
    recent_session_event_cache: Mutex<Option<pending_approval::RecentSessionEventCache>>,
    wechat_claw_logins: Mutex<WechatClawLoginState>,
    wechat_claw_sync: Mutex<Option<WechatClawSyncHandle>>,
    wechat_claw_sync_update: Mutex<()>,
    wechat_claw_session_guard: Mutex<WechatClawSessionGuard>,
    waiting_watcher_shutdown: Mutex<Option<oneshot::Sender<()>>>,
    waiting_watcher_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    waiting_watcher_sync: Mutex<()>,
    session_scan_wake: Arc<Notify>,
    restart_settled: Notify,
    codey_router_migrate_report: RwLock<Option<crate::codey_router_session_migrate::MigrateReport>>,
    session_provider_migrate_report: RwLock<Option<Value>>,
    #[cfg(test)]
    restart_operation_pending: Notify,
    shutdown_reason: watch::Sender<Option<AppShutdownReason>>,
    storage_cleanup_scan: Mutex<Option<storage_cleanup::ActiveStorageScan>>,
    storage_cleanup_snapshot: Mutex<Option<crate::storage_cleanup::ScanSnapshot>>,
}

struct ScheduledRestart {
    cancel: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

struct RestartInProgressGuard {
    state: Arc<AppState>,
}

impl Drop for RestartInProgressGuard {
    fn drop(&mut self) {
        self.state
            .restart_in_progress
            .store(false, Ordering::Release);
        self.state.restart_settled.notify_waiters();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppShutdownReason {
    CodexExited,
    RuntimeRestartFailed,
}

/// An unreadable config falls back to defaults for this launch. The broken
/// files are copied aside first because saving the defaults rotates them
/// through the backup chain.
fn load_config_or_defaults(store: &ConfigStore) -> (CodeyConfig, Option<String>) {
    let error = match store.load() {
        Ok(config) => return (config, None),
        Err(error) => error,
    };
    let preserved = store.preserve_unreadable();
    let preserved = if preserved.is_empty() {
        String::new()
    } else {
        let paths = preserved
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join("、");
        format!("；原文件已另存为：{paths}")
    };
    let message = format!(
        "Codey 配置无法读取，已使用安全默认值启动；请先检查或恢复配置文件：{error:#}{preserved}"
    );
    error_log::record_failure(
        "config_load_failed",
        "load_codey_config_at_startup",
        message.clone(),
        json!({ "path": store.path().display().to_string() }),
    );
    (CodeyConfig::default(), Some(message))
}

impl Default for AppState {
    fn default() -> Self {
        Self::with_store(ConfigStore::default())
    }
}

impl AppState {
    fn with_store(store: ConfigStore) -> Self {
        let (config, config_load_error) = load_config_or_defaults(&store);
        let persisted_waiting_notifications = initial_waiting_notifications(&store, &[]);
        let (shutdown_reason, _) = watch::channel(None);
        Self {
            store,
            config: RwLock::new(config),
            config_write_lock: Mutex::new(()),
            config_apply: BlockingMutex::new(config_apply::ApplyQueue::default()),
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
            #[cfg(test)]
            slow_apply_test: slow_apply_tests::TestHooks::default(),
            provider_model_sync_lock: Mutex::new(()),
            http_client: tokio::sync::OnceCell::new(),
            #[cfg(test)]
            webhook_http_client_override: None,
            #[cfg(test)]
            notification_codex_home: None,
            #[cfg(test)]
            stats_codex_home: None,
            #[cfg(test)]
            notification_watcher_failure: AtomicBool::new(false),
            #[cfg(test)]
            notification_watcher_started: Notify::new(),
            wechat_claw_login_http_client: wechat_claw_login_http_client(),
            account_usage_cache: Mutex::new(account_usage::AccountUsageCache::default()),
            official_account_lock: Mutex::new(()),
            official_account_logins: Mutex::new(Default::default()),
            official_account_usage: Mutex::new(Default::default()),
            runtime: Mutex::new(None),
            failed_runtime_start: Mutex::new(None),
            runtime_operation: Mutex::new(()),
            model_delivery_lock: Mutex::new(()),
            startup_error: RwLock::new(config_load_error),
            codex_app_version_cache: Mutex::new(None),
            restart_in_progress: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            restart_task: Mutex::new(None),
            runtime_generation: AtomicU64::new(0),
            runtime_intent: watch::channel(0).0,
            #[cfg(any(windows, test))]
            codex_crash_recovery: Mutex::new(runtime::CrashRecoveryBudget::default()),
            session_titles: RwLock::new(HashMap::new()),
            session_metadata_cache: BlockingMutex::new(
                session_metadata::SessionMetadataCache::default(),
            ),
            completion_probe_cache: BlockingMutex::new(
                pending_approval::RecentSessionEventCache::default(),
            ),
            notification_title_cache: BlockingMutex::new(Default::default()),
            notification_title_query: Arc::new(tokio::sync::Semaphore::new(1)),
            #[cfg(test)]
            session_metadata_cache_contended: Notify::new(),
            persisted_waiting_notifications: Mutex::new(persisted_waiting_notifications),
            notification_waiting_snapshot: RwLock::new(Default::default()),
            notification_outbox: tokio::sync::OnceCell::new(),
            notification_delivery_wake: Notify::new(),
            notification_delivery_stop: watch::channel(false).0,
            recent_session_event_cache: Mutex::new(Some(
                pending_approval::RecentSessionEventCache::default(),
            )),
            wechat_claw_logins: Mutex::new(WechatClawLoginState::default()),
            wechat_claw_sync: Mutex::new(None),
            wechat_claw_sync_update: Mutex::new(()),
            wechat_claw_session_guard: Mutex::new(WechatClawSessionGuard::default()),
            waiting_watcher_shutdown: Mutex::new(None),
            waiting_watcher_task: Mutex::new(None),
            waiting_watcher_sync: Mutex::new(()),
            session_scan_wake: Arc::new(Notify::new()),
            restart_settled: Notify::new(),
            codey_router_migrate_report: RwLock::new(None),
            session_provider_migrate_report: RwLock::new(None),
            #[cfg(test)]
            restart_operation_pending: Notify::new(),
            shutdown_reason,
            storage_cleanup_scan: Mutex::new(None),
            storage_cleanup_snapshot: Mutex::new(None),
        }
    }

    pub(crate) async fn http_client(
        &self,
    ) -> Result<&crate::system_proxy_client::SystemProxyClient, String> {
        self.http_client
            .get_or_try_init(|| async {
                tokio::task::spawn_blocking(|| {
                    crate::system_proxy_client::SystemProxyClient::new_blocking(|| {
                        reqwest::Client::builder()
                            .user_agent(format!("Codey/{}", env!("CARGO_PKG_VERSION")))
                            .connect_timeout(Duration::from_secs(5))
                        // TLS: system trust store via rustls native roots. Model sync
                        // does not carry Codey-owned certificates.
                    })
                })
                .await
                .map_err(|error| format!("创建共享 HTTP 客户端的任务异常退出：{error}"))?
                .map_err(|error| format!("创建共享 HTTP 客户端失败：{error:#}"))
            })
            .await
    }
}

fn bridge_string(payload: &Value, name: &str) -> Result<String, String> {
    match payload.get(name) {
        None => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(format!("{name} 必须是字符串")),
    }
}

fn required_bridge_string(payload: &Value, name: &str) -> Result<String, String> {
    let value = bridge_string(payload, name)?;
    if value.trim().is_empty() {
        return Err(format!("{name} 不能为空"));
    }
    Ok(value)
}

const MAX_BRIDGE_ID_BYTES: usize = 256;

fn bridge_id(payload: &Value, name: &str) -> Result<String, String> {
    match payload.get(name) {
        None => Ok(String::new()),
        Some(Value::String(value)) if value.len() <= MAX_BRIDGE_ID_BYTES => Ok(value.clone()),
        Some(Value::String(_)) => Err(format!("{name} 超过 {MAX_BRIDGE_ID_BYTES} 字节")),
        Some(_) => Err(format!("{name} 必须是字符串")),
    }
}

fn bridge_string_array(payload: &Value, name: &str, limit: usize) -> Result<Vec<String>, String> {
    let items = match payload.get(name) {
        None => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(format!("{name} 必须是字符串数组")),
    };
    let mut values = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let value = item
            .as_str()
            .ok_or_else(|| format!("{name}[{index}] 必须是字符串"))?;
        if value.len() > MAX_BRIDGE_ID_BYTES {
            return Err(format!("{name}[{index}] 超过 {MAX_BRIDGE_ID_BYTES} 字节"));
        }
        let value = value.trim();
        if values.len() < limit && !value.is_empty() {
            values.push(value.to_owned());
        }
    }
    Ok(values)
}

fn invalid_bridge_argument(message: impl AsRef<str>) -> Value {
    json!({"status":"failed", "code":"invalid_argument", "message":message.as_ref()})
}

impl AppState {
    pub fn request_shutdown(&self) {
        self.request_shutdown_with_reason(AppShutdownReason::CodexExited);
    }

    fn request_shutdown_with_reason(&self, reason: AppShutdownReason) {
        self.shutting_down.store(true, Ordering::Release);
        self.cancel_pending_runtime_recovery();
        self.shutdown_reason.send_if_modified(|current| {
            if current.is_some() {
                return false;
            }
            *current = Some(reason);
            true
        });
    }

    fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    fn cancel_pending_runtime_recovery(&self) {
        self.runtime_intent
            .send_modify(|intent| *intent = intent.wrapping_add(1));
    }

    pub async fn wait_for_shutdown(&self) -> AppShutdownReason {
        let mut shutdown_reason = self.shutdown_reason.subscribe();
        loop {
            if let Some(reason) = *shutdown_reason.borrow_and_update() {
                return reason;
            }
            if shutdown_reason.changed().await.is_err() {
                return AppShutdownReason::CodexExited;
            }
        }
    }

    pub async fn bridge_request(self: &Arc<Self>, path: String, payload: Value) -> Value {
        if let Some(command) = path.strip_prefix("/api/") {
            return invoke_api(self, command, payload).await;
        }
        match path.as_str() {
            "/settings/get" => {
                let config = self.config.read().await.clone();
                let mut value = serde_json::to_value(redacted_config(&config))
                    .expect("CodeyConfig must be JSON-serializable");
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "currentProviderSnapshot".into(),
                        json_current_provider_snapshot(&config),
                    );
                }
                value
            }
            "/codex-model-catalog" => models::runtime_renderer_model_catalog(self)
                .await
                .unwrap_or_else(api_error_message),
            "/backend/status" => {
                let mut value = runtime_status(self).await.unwrap_or_else(api_error_message);
                if let Some(object) = value.as_object_mut() {
                    object.insert("status".into(), Value::String("ok".into()));
                }
                value
            }
            "/backend/health" => json!({"status":"ok"}),
            "/account/usage" => account_usage_snapshot(self).await,
            "/account/identity" => {
                let home = codex_home().to_path_buf();
                blocking_value("读取官方账号身份", move || {
                    account_usage::account_identity_for_home(&home)
                })
                .await
            }
            _ => self
                .session_bridge_request(&path, payload)
                .await
                .unwrap_or_else(invalid_bridge_argument),
        }
    }

    async fn session_bridge_request(
        self: &Arc<Self>,
        path: &str,
        payload: Value,
    ) -> Result<Value, String> {
        Ok(match path {
            "/session/provider/inspect" => {
                let id = bridge_id(&payload, "sessionId")?;
                let id = crate::session_metadata::normalize_session_id(&id).to_owned();
                blocking_value("读取会话供应商", move || {
                    crate::session_provider_migrate::inspect(codex_home(), &id)
                })
                .await
            }
            "/session/provider/migrate" => {
                let id = bridge_id(&payload, "sessionId")?;
                let request = crate::session_provider_migrate::Request {
                    session_id: crate::session_metadata::normalize_session_id(&id).to_owned(),
                    expected_source_provider: required_bridge_string(
                        &payload,
                        "expectedSourceProvider",
                    )?,
                    target_provider: required_bridge_string(&payload, "targetProvider")?,
                };
                runtime::schedule_session_provider_migrate(self, request)
                    .await
                    .inspect_err(|error| {
                        error_log::record_failure(
                            "session_provider_migrate_failed",
                            "prepare_session_provider_migration",
                            error.clone(),
                            json!({}),
                        );
                    })
                    .unwrap_or_else(api_error_message)
            }
            "/session/provider/result" => {
                let result = self.session_provider_migrate_report.write().await.take();
                json!({"status":"ok", "result":result})
            }
            "/session/wake-watcher" => {
                self.session_scan_wake.notify_one();
                json!({"status":"ok"})
            }
            "/session/completion-state" => {
                let session_id = bridge_id(&payload, "sessionId")?.trim().to_owned();
                let turn_id = bridge_id(&payload, "turnId")?.trim().to_owned();
                if session_id.is_empty() || turn_id.is_empty() {
                    return Err("缺少会话或轮次 ID".into());
                }
                match with_completion_probe_cache(self, session_id, turn_id).await {
                    Ok(result) => result,
                    Err(error) => api_error_message(error),
                }
            }
            "/session/last-model-request" => last_model_request(self, &payload).await,
            "/session/stats" => conversation_stats(self, &payload).await,
            "/session/titles" => cache_session_titles(self, &payload).await,
            "/session/timestamps" => {
                let session_ids =
                    bridge_string_array(&payload, "sessionIds", MAX_VISIBLE_SESSION_TIMESTAMPS)?;
                let home = codex_home();
                match with_session_metadata_cache(
                    self,
                    "读取侧边栏会话时间",
                    move |cache| cache.resolve_session_timestamps(home, &session_ids),
                )
                .await
                {
                    Ok(timestamps) => json!({"status":"ok", "timestamps": timestamps}),
                    Err(error) => api_error_message(error),
                }
            }
            "/session/delete" => {
                let session_id = required_bridge_string(&payload, "sessionId")?;
                let title = bridge_string(&payload, "title")?;
                delete_session_record(self, session_id, title)
                    .await
                    .unwrap_or_else(api_error_message)
            }
            "/session/export/start" => {
                let session_id = required_bridge_string(&payload, "sessionId")?;
                let home = codex_home();
                blocking_value("准备会话导出", move || {
                    session_transfer::start_export_transfer(home, &session_id)
                })
                .await
            }
            "/session/export/chunk" => {
                let transfer_id = required_bridge_string(&payload, "transferId")?;
                let offset = argument::<u64>(&payload, "offset")?;
                let home = codex_home();
                blocking_value("读取会话导出分块", move || {
                    session_transfer::read_export_transfer_chunk(home, &transfer_id, offset)
                })
                .await
            }
            "/session/export/finish" | "/session/export/abort" => {
                let transfer_id = required_bridge_string(&payload, "transferId")?;
                let home = codex_home();
                blocking_value("清理会话导出", move || {
                    session_transfer::finish_export_transfer(home, &transfer_id)?;
                    Ok(json!({"status": "ok"}))
                })
                .await
            }
            "/session/import/start" => {
                let home = codex_home();
                blocking_value("准备会话导入", move || {
                    session_transfer::start_import_transfer(home)
                })
                .await
            }
            "/session/import/chunk" => {
                let transfer_id = required_bridge_string(&payload, "transferId")?;
                let data = required_bridge_string(&payload, "data")?;
                let offset = argument::<u64>(&payload, "offset")?;
                let home = codex_home();
                blocking_value("写入会话导入分块", move || {
                    session_transfer::append_import_transfer_chunk(
                        home,
                        &transfer_id,
                        offset,
                        &data,
                    )
                })
                .await
            }
            "/session/import/finish" => {
                let transfer_id = required_bridge_string(&payload, "transferId")?;
                let project_path = bridge_string(&payload, "projectPath")?;
                let home = codex_home();
                let config = self.config.read().await.clone();
                blocking_value("完成会话导入", move || {
                    session_transfer::finish_import_transfer_for_config(
                        home,
                        &project_path,
                        &transfer_id,
                        &config,
                    )
                })
                .await
            }
            "/session/import/abort" => {
                let transfer_id = required_bridge_string(&payload, "transferId")?;
                let home = codex_home();
                blocking_value("清理会话导入", move || {
                    session_transfer::abort_import_transfer(home, &transfer_id)?;
                    Ok(json!({"status": "ok"}))
                })
                .await
            }
            "/session/delete-messages" => {
                if payload
                    .get("restartCodex")
                    .is_some_and(|value| !value.is_boolean())
                {
                    return Err("restartCodex 必须是布尔值".into());
                }
                delete_selected_messages(codex_home().to_path_buf(), payload, || {
                    schedule_restart_codey_runtime(self)
                })
                .await
                .unwrap_or_else(api_error_message)
            }
            _ => json!({"status":"failed","message":format!("未知 Codey 路由：{path}")}),
        })
    }
}

pub fn make_bridge_handler(state: &Arc<AppState>) -> codey_runtime_core::bridge::BridgeHandler {
    let state_ref = Arc::clone(state);
    cdp::bridge_handler(move |path, payload| {
        let state_ref = state_ref.clone();
        async move { state_ref.bridge_request(path, payload).await }
    })
}

async fn with_session_metadata_cache<T, F>(
    state: &Arc<AppState>,
    operation: &'static str,
    task: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&mut session_metadata::SessionMetadataCache) -> T + Send + 'static,
{
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        let mut cache = match state.session_metadata_cache.try_lock() {
            Ok(cache) => cache,
            Err(std::sync::TryLockError::WouldBlock) => {
                state.session_metadata_cache_contended.notify_one();
                state
                    .session_metadata_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        };
        #[cfg(not(test))]
        let mut cache = state
            .session_metadata_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        task(&mut cache)
    })
    .await
    .map_err(|error| format!("{operation}任务异常退出：{error}"))
}

async fn with_completion_probe_cache(
    state: &Arc<AppState>,
    session_id: String,
    turn_id: String,
) -> Result<Value, String> {
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        let mut cache = state
            .completion_probe_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let events = cache.refresh(codex_home());
        completion_state_response(&events, &session_id, &turn_id)
    })
    .await
    .map_err(|error| format!("确认会话完成状态任务异常退出：{error}"))
}

fn completion_state_response(
    events: &pending_approval::RecentSessionEvents,
    session_id: &str,
    turn_id: &str,
) -> Value {
    let lifecycle = match events.session_statuses.get(session_id) {
        Some(pending_approval::SessionLifecycleStatus::Idle) => "idle",
        Some(pending_approval::SessionLifecycleStatus::Running) => "running",
        Some(pending_approval::SessionLifecycleStatus::Error) => "error",
        Some(pending_approval::SessionLifecycleStatus::Waiting) => "waiting",
        None => "unknown",
    };
    let completed = events.completed_turns.iter().find(|completed| {
        completed.session_id == session_id
            && completed.turn_id == turn_id
            && !completed.is_snapshot_replay
    });
    let aborted = events.aborted_turns.iter().find(|aborted| {
        aborted.session_id == session_id
            && aborted.turn_id == turn_id
            && !aborted.is_snapshot_replay
    });
    let terminal_kind = if completed.is_some() {
        Some("completed")
    } else if aborted.is_some() {
        Some("aborted")
    } else {
        None
    };
    let turn_known = events
        .started_turns
        .iter()
        .any(|started| started.session_id == session_id && started.turn_id == turn_id)
        || events
            .completed_turns
            .iter()
            .any(|completed| completed.session_id == session_id && completed.turn_id == turn_id)
        || events
            .aborted_turns
            .iter()
            .any(|aborted| aborted.session_id == session_id && aborted.turn_id == turn_id)
        || events
            .pending_approvals
            .iter()
            .any(|pending| pending.session_id == session_id && pending.turn_id == turn_id)
        || events
            .turn_configurations
            .get(session_id)
            .is_some_and(|configurations| configurations.contains_key(turn_id));

    json!({
        "status": "ok",
        "sessionId": session_id,
        "turnId": turn_id,
        "sessionKnown": events.session_statuses.contains_key(session_id),
        "turnKnown": turn_known,
        "lifecycle": lifecycle,
        "terminal": terminal_kind.is_some(),
        "terminalKind": terminal_kind,
        "completedAt": completed.and_then(|completed| completed.completed_at),
    })
}

async fn save_config_to_store(state: &AppState, config: &CodeyConfig) -> Result<(), String> {
    let store = state.store.clone();
    let config = config.clone();
    tokio::task::spawn_blocking(move || store.save(&config))
        .await
        .map_err(|error| format!("保存 Codey 配置任务异常退出：{error}"))?
        .map_err(|error| error.to_string())
}

pub(super) const USER_CONFIG_PARSE_ERROR_PREFIX: &str = "用户 Codex 配置无法解析，已拒绝启动";

pub(super) async fn prepare_routes_for_current_launch(state: &Arc<AppState>) -> Result<(), String> {
    let home = codex_home().to_path_buf();
    let model_home = home.clone();
    let channel_config = state.config.read().await.clone();
    let catalog_app_path = channel_config.codex_app_path.clone();
    let order_app_path = catalog_app_path.clone();
    let (snapshot, official_status) = tokio::task::spawn_blocking(move || -> Result<_, String> {
        let snapshot = codex_provider::current_provider_snapshot_for_config(&home, &channel_config)
            .map_err(|error| format!("{USER_CONFIG_PARSE_ERROR_PREFIX}：{error:#}"))?;
        let official_status = codex_provider::current_official_account_profile_status_for_launch(
            &home,
            &channel_config.codex_app_path,
            &channel_config,
        )
        .map_err(|error| format!("检测 Codex 官方账号登录状态失败：{error:#}"))?;
        Ok((snapshot, official_status))
    })
    .await
    .map_err(|error| format!("读取启动 provider 和登录状态的任务异常退出：{error}"))??;
    let available_official_models = if snapshot.uses_official_account_auth {
        tokio::task::spawn_blocking(move || {
            let catalog_dir = crate::codex_config::codey_model_catalog_dir();
            let user_catalog =
                crate::codex_config::configured_user_model_catalog_path(&model_home, &catalog_dir)?;
            model_catalog::available_official_models(
                &model_home,
                &catalog_dir,
                user_catalog.as_deref(),
                &catalog_app_path,
            )
            .map(|models| {
                models
                    .into_iter()
                    .map(|model| model.slug)
                    .collect::<Vec<_>>()
            })
        })
        .await
        .map_err(|error| format!("读取官方模型目录的任务异常退出：{error}"))?
        .map_err(|error| format!("读取官方模型目录失败：{error:#}"))?
    } else {
        Vec::new()
    };

    let third_party_order = if snapshot.uses_official_account_auth {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(move || {
            model_catalog::official_model_order(
                codex_home(),
                &crate::codex_config::codey_model_catalog_dir(),
                &order_app_path,
            )
        })
        .await
        .map_err(|error| format!("读取模型排序的任务异常退出：{error}"))?
    };
    let _config_write_guard = state.config_write_lock.lock().await;
    let previous = state.config.read().await.clone();
    let mut next = route_config_for_official_probe(&previous, &snapshot, official_status)?;
    let migration = next.migrate_current_provider_model_lists(&snapshot);
    if snapshot.uses_official_account_auth {
        next.synchronize_official_model_selection(
            &snapshot.ownership_key,
            &available_official_models,
        );
        next = next.normalize();
    } else {
        crate::model_order::apply_provider_order(
            &mut next,
            &snapshot.ownership_key,
            &third_party_order,
        );
    }

    if persisted_config_changed(&previous, &next) {
        if next.settings_revision == previous.settings_revision {
            next.settings_revision = previous.settings_revision.saturating_add(1);
        }
        save_config_to_store(state, &next).await.map_err(|error| {
            if migration.changed() {
                format!("迁移模型清单失败，已保持原数据：{error}")
            } else {
                format!("保存启动准备结果失败：{error}")
            }
        })?;
    }
    next.attach_current_provider_snapshot(snapshot);
    *state.config.write().await = next;
    Ok(())
}

fn route_config_for_official_probe(
    previous: &CodeyConfig,
    snapshot: &codex_provider::ProviderSnapshot,
    official_status: OfficialAccountProfileStatus,
) -> Result<CodeyConfig, String> {
    let mut next = previous.clone();
    match official_status {
        OfficialAccountProfileStatus::Available => {
            next = next.normalize();
            next.official_account_available_this_launch = true;
            next.official_account_status_this_launch = LaunchOfficialAccountStatus::Authenticated;
        }
        OfficialAccountProfileStatus::Unavailable { reason } => {
            next = apply_unavailable_official_probe(next, snapshot, reason)?;
        }
        OfficialAccountProfileStatus::Unknown { reason } => {
            if should_attempt_official_launch_when_auth_unknown(previous, snapshot) {
                next = next.normalize();
                next.official_account_available_this_launch = true;
                next.official_account_status_this_launch = LaunchOfficialAccountStatus::Unknown;
                error_log::record_failure_with_metadata(
                    "official_auth_probe_inconclusive",
                    "prepare_routes_for_current_launch",
                    reason,
                    error_log::FailureMetadata {
                        stage: Some("startup.auth_probe".to_string()),
                        recoverable: Some(true),
                    },
                    official_auth_route_diagnostics(
                        previous,
                        snapshot,
                        "unknown",
                        "launch_with_official_auth",
                    ),
                );
            } else {
                next.official_account_available_this_launch = false;
                next.official_account_status_this_launch = LaunchOfficialAccountStatus::Unknown;
                error_log::record_failure_with_metadata(
                    "official_auth_probe_inconclusive",
                    "prepare_routes_for_current_launch",
                    reason,
                    error_log::FailureMetadata {
                        stage: Some("startup.auth_probe".to_string()),
                        recoverable: Some(true),
                    },
                    official_auth_route_diagnostics(
                        previous,
                        snapshot,
                        "unknown",
                        "third_party_provider",
                    ),
                );
            }
        }
    }
    Ok(next)
}

fn apply_unavailable_official_probe(
    mut next: CodeyConfig,
    snapshot: &codex_provider::ProviderSnapshot,
    reason: String,
) -> Result<CodeyConfig, String> {
    let official_current = snapshot.uses_official_account_auth;
    let fallback = if official_current {
        "startup_blocked"
    } else {
        "third_party_provider"
    };
    let diagnostics = official_auth_route_diagnostics(&next, snapshot, "unauthenticated", fallback);
    if official_current {
        let error = format!(
            "当前 Codex 没有可用的官方账号登录；请先在 Codex 中完成官方账号登录。认证诊断：{reason}"
        );
        error_log::record_failure_with_metadata(
            "official_auth_unavailable",
            "prepare_routes_for_current_launch",
            error.clone(),
            error_log::FailureMetadata {
                stage: Some("startup.auth_probe".to_string()),
                recoverable: Some(true),
            },
            diagnostics,
        );
        return Err(error);
    }
    error_log::record_failure_with_metadata(
        "official_auth_unavailable",
        "prepare_routes_for_current_launch",
        reason,
        error_log::FailureMetadata {
            stage: Some("startup.auth_probe".to_string()),
            recoverable: Some(true),
        },
        diagnostics,
    );
    next.official_account_available_this_launch = false;
    next.official_account_status_this_launch = LaunchOfficialAccountStatus::Unauthenticated;
    Ok(next)
}

fn official_auth_route_diagnostics(
    config: &CodeyConfig,
    snapshot: &codex_provider::ProviderSnapshot,
    probe_status: &str,
    fallback: &str,
) -> serde_json::Value {
    serde_json::json!({
        "probeStatus": probe_status,
        "fallback": fallback,
        "currentProviderId": snapshot.id,
        "currentProviderOfficial": snapshot.uses_official_account_auth,
        "currentProviderIsThirdParty": !snapshot.uses_official_account_auth,
        "officialAccountAvailableBeforeProbe": config.official_account_available_this_launch,
        "officialAccountStatusBeforeProbe": config.official_account_status_this_launch,
        "credentialsIncluded": false,
    })
}

fn should_attempt_official_launch_when_auth_unknown(
    config: &CodeyConfig,
    snapshot: &codex_provider::ProviderSnapshot,
) -> bool {
    snapshot.uses_official_account_auth && config.profiles.iter().any(|profile| profile.enabled)
}

fn persisted_config_changed(previous: &CodeyConfig, next: &CodeyConfig) -> bool {
    let mut previous = previous.clone();
    let mut next = next.clone();
    previous.official_account_available_this_launch = false;
    next.official_account_available_this_launch = false;
    previous.official_account_status_this_launch = LaunchOfficialAccountStatus::Unauthenticated;
    next.official_account_status_this_launch = LaunchOfficialAccountStatus::Unauthenticated;
    previous.current_provider_snapshot = None;
    next.current_provider_snapshot = None;
    previous != next
}

pub async fn invoke_api(state: &Arc<AppState>, command: &str, args: Value) -> Value {
    let result = match command {
        "list_official_accounts"
        | "start_official_account_login"
        | "submit_official_account_login_callback"
        | "poll_official_account_login"
        | "cancel_official_account_login"
        | "import_current_codex_login"
        | "import_official_account_credential"
        | "export_official_account_credential"
        | "set_default_official_account"
        | "remove_official_account"
        | "query_official_account_usage"
        | "query_official_account_subscription"
        | "store_official_account_usage" => {
            official_accounts::invoke(state, command, &args, codex_home()).await
        }
        "list_channels" => channels::list_channels(state).await,
        "select_channel" => {
            let lock = if let Some(id) = args["channelId"]
                .as_str()
                .and_then(|id| id.strip_prefix("official:"))
            {
                Some(state.official_account_usage.lock().await.refresh_lock(id))
            } else {
                None
            };
            let _switch = match lock {
                Some(lock) => Some(lock.lock_owned().await),
                None => None,
            };
            channels::change_channel(state, &args, false).await
        }
        "set_channel_default_model" => channels::change_channel(state, &args, true).await,
        "load_codey_config" => load_codey_config(state).await,
        "subagent_runtime_overview" => subagent_runtime_overview(state).await,
        "save_codey_config" => match codey_config_save_input(&args) {
            Ok(input) => save_codey_config_input(state, input).await,
            Err(error) => Err(error),
        },
        "sync_current_provider" => sync_current_provider_command(state).await,
        "fetch_route_models" => match (
            optional_argument::<String>(&args, "routeId"),
            argument::<u64>(&args, "expectedRevision"),
        ) {
            (Ok(route_id), Ok(expected_revision)) => {
                fetch_route_models(state, route_id, expected_revision).await
            }
            (Err(error), _) | (_, Err(error)) => Err(error),
        },
        "save_selected_models" => match (
            argument::<Vec<String>>(&args, "officialModels"),
            argument::<Vec<String>>(&args, "thirdPartyModels"),
            optional_argument::<Vec<String>>(&args, "manualThirdPartyModels"),
            optional_argument::<Vec<String>>(&args, "deletedThirdPartyModels"),
            optional_argument::<bool>(&args, "supportsAutoReview"),
            optional_argument::<Option<String>>(&args, "routeId").map(Option::flatten),
            optional_argument::<Vec<String>>(&args, "supports1MContextModels"),
            optional_argument::<BTreeMap<String, crate::config::ModelContextConfig>>(
                &args,
                "modelContexts",
            ),
            optional_argument::<crate::model_order::ModelOrderMode>(&args, "modelOrderMode"),
        ) {
            (
                Ok(official_models),
                Ok(third_party_models),
                Ok(manual_third_party_models),
                Ok(deleted_third_party_models),
                Ok(supports_auto_review),
                Ok(route_id),
                Ok(supports_1m_context_models),
                Ok(model_contexts),
                Ok(model_order_mode),
            ) => {
                save_selected_models(
                    state,
                    official_models,
                    third_party_models,
                    manual_third_party_models.unwrap_or_default(),
                    deleted_third_party_models.unwrap_or_default(),
                    supports_auto_review,
                    route_id,
                    supports_1m_context_models,
                    model_contexts,
                    model_order_mode,
                )
                .await
            }
            (Err(error), _, _, _, _, _, _, _, _)
            | (_, Err(error), _, _, _, _, _, _, _)
            | (_, _, Err(error), _, _, _, _, _, _)
            | (_, _, _, Err(error), _, _, _, _, _)
            | (_, _, _, _, Err(error), _, _, _, _)
            | (_, _, _, _, _, Err(error), _, _, _)
            | (_, _, _, _, _, _, Err(error), _, _)
            | (_, _, _, _, _, _, _, Err(error), _)
            | (_, _, _, _, _, _, _, _, Err(error)) => Err(error),
        },
        "save_default_model" => match (
            string_argument(&args, "model"),
            optional_argument::<String>(&args, "routeId"),
        ) {
            (Ok(model), Ok(route_id)) => save_default_model(state, model, route_id).await,
            (Err(error), _) | (_, Err(error)) => Err(error),
        },
        "save_official_route_models" => match (
            string_argument(&args, "routeId"),
            argument::<Vec<String>>(&args, "models"),
            optional_argument::<Vec<String>>(&args, "knownOfficialModels"),
            optional_argument::<Vec<String>>(&args, "supports1MContextModels"),
            optional_argument::<bool>(&args, "enabled"),
            optional_argument::<bool>(&args, "showAccountUsageInHeader"),
            optional_argument::<BTreeMap<String, crate::config::ModelContextConfig>>(
                &args,
                "modelContexts",
            ),
        ) {
            (
                Ok(route_id),
                Ok(models),
                Ok(known_official_models),
                Ok(context_models),
                Ok(enabled),
                Ok(show_usage),
                Ok(model_contexts),
            ) => {
                save_official_route_models(
                    state,
                    route_id,
                    models,
                    known_official_models,
                    context_models,
                    enabled,
                    show_usage,
                    model_contexts,
                )
                .await
            }
            (Err(error), _, _, _, _, _, _)
            | (_, Err(error), _, _, _, _, _)
            | (_, _, Err(error), _, _, _, _)
            | (_, _, _, Err(error), _, _, _)
            | (_, _, _, _, Err(error), _, _)
            | (_, _, _, _, _, Err(error), _)
            | (_, _, _, _, _, _, Err(error)) => Err(error),
        },
        "runtime_status" => {
            let refresh_injection_status = args
                .get("refreshInjectionStatus")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            runtime_status_with_options(state, refresh_injection_status).await
        }
        "open_route_request_logs" => open_route_request_logs(state).await,
        "query_route_request_logs" => {
            match serde_json::from_value::<RouteRequestLogQuery>(args.clone()) {
                Ok(query) => query_route_request_logs(state, query).await,
                Err(error) => Err(format!("请求日志查询参数无效：{error}")),
            }
        }
        "query_route_request_log_stats" => {
            match serde_json::from_value::<RouteRequestLogQuery>(args.clone()) {
                Ok(query) => query_route_request_log_stats(state, query).await,
                Err(error) => Err(format!("请求日志统计参数无效：{error}")),
            }
        }
        "clear_route_request_logs" => clear_route_request_logs(state).await,
        "restart_codey" => schedule_restart_codey_runtime(state).await,
        "codey_router_session_diagnosis" => codey_router_session_diagnosis(state).await,
        "migrate_codey_router_sessions" => match string_argument(&args, "targetProvider") {
            Ok(target_provider) => {
                schedule_migrate_codey_router_sessions(state, target_provider).await
            }
            Err(error) => Err(error),
        },
        "test_notification_channel" => {
            match argument::<NotificationChannelConfig>(&args, "channel") {
                Ok(channel) => test_notification_channel(state, channel).await,
                Err(error) => Err(error),
            }
        }
        "start_wechat_claw_login" => start_wechat_claw_login(state).await,
        "poll_wechat_claw_login" => match string_argument(&args, "loginId") {
            Ok(login_id) => poll_wechat_claw_login(state, login_id).await,
            Err(error) => Err(error),
        },
        "optimize_prompt" => match string_argument(&args, "text") {
            Ok(text) => optimize_prompt_command(state, text).await,
            Err(error) => Err(error),
        },
        "test_prompt_optimization" => {
            match optional_argument::<PromptOptimizationConfig>(&args, "config") {
                Ok(draft) => test_prompt_optimization_command(state, draft).await,
                Err(error) => Err(error),
            }
        }
        "fetch_prompt_optimization_models" => {
            match optional_argument::<PromptOptimizationConfig>(&args, "config") {
                Ok(draft) => fetch_prompt_optimization_models_command(state, draft).await,
                Err(error) => Err(error),
            }
        }
        "plugin_marketplace_status" => plugin_marketplace_status().await,
        "check_codex_config" => config_repair::check_codex_config().await,
        "codex_extensions" => extensions::invoke(state, &args).await,
        "repair_codex_config" => config_repair::repair_codex_config(state).await,
        "repair_plugin_marketplace" => repair_plugin_marketplace().await,
        "scan_storage_cleanup"
        | "cancel_storage_cleanup_scan"
        | "get_storage_cleanup_scan_progress"
        | "execute_storage_cleanup"
        | "reveal_storage_cleanup_path" => storage_cleanup::invoke(state, command, &args).await,
        _ => Err(format!("未知 Codey API 命令：{command}")),
    };
    result.unwrap_or_else(api_error_message)
}

pub async fn open_route_request_logs(_state: &Arc<AppState>) -> Result<Value, String> {
    Err("当前版本不再提供进程内请求日志".to_string())
}

pub async fn query_route_request_logs(
    state: &Arc<AppState>,
    query: RouteRequestLogQuery,
) -> Result<Value, String> {
    let backend = state.config.read().await.route_request_log.backend;
    let root = codey_runtime_core::paths::default_app_state_dir();
    let page = tokio::task::spawn_blocking(move || {
        crate::route_request_log::query_route_request_logs(&root, backend, query)
    })
    .await
    .map_err(|error| format!("请求日志查询任务异常退出：{error}"))?
    .map_err(|error| format!("查询请求日志失败：{error:#}"))?;
    serde_json::to_value(page).map_err(|error| format!("请求日志查询结果序列化失败：{error}"))
}

async fn query_route_request_log_stats(
    state: &Arc<AppState>,
    query: RouteRequestLogQuery,
) -> Result<Value, String> {
    let backend = state.config.read().await.route_request_log.backend;
    let root = codey_runtime_core::paths::default_app_state_dir();
    let stats = tokio::task::spawn_blocking(move || {
        crate::route_request_log::query_route_request_log_stats(&root, backend, query)
    })
    .await
    .map_err(|error| format!("请求日志统计任务异常退出：{error}"))?
    .map_err(|error| format!("查询请求日志统计失败：{error:#}"))?;
    let mut value =
        serde_json::to_value(stats).map_err(|error| format!("请求日志统计序列化失败：{error}"))?;
    value["recordingHealth"] = serde_json::Value::Null;
    Ok(value)
}

pub async fn clear_route_request_logs(state: &Arc<AppState>) -> Result<Value, String> {
    let _runtime_operation = state.runtime_operation.lock().await;
    let recording_enabled = {
        let config = state.config.read().await;
        config.route_request_log.enabled
            && config.route_request_log.sample_rate_per_million > 0
            && config.local_router_enabled
    };
    let root = codey_runtime_core::paths::default_app_state_dir();
    let result = match tokio::task::spawn_blocking(move || {
        crate::route_request_log::clear_route_request_log_files(&root, recording_enabled)
    })
    .await
    {
        Ok(result) => result,
        Err(error) => crate::route_request_log::RouteRequestLogClearResult::failed(
            recording_enabled,
            format!("请求日志清理任务异常退出：{error}"),
        ),
    };
    serde_json::to_value(result).map_err(|error| format!("请求日志清理结果序列化失败：{error}"))
}

async fn subagent_runtime_overview(state: &Arc<AppState>) -> Result<Value, String> {
    let config = state.config.read().await.clone();
    tokio::task::spawn_blocking(move || {
        let codey_home = crate::config::default_config_path();
        let overview = crate::subagent_overview::build(
            codey_home
                .parent()
                .ok_or_else(|| "Codey 配置路径缺少父目录".to_string())?,
            codex_home(),
            &config,
        )
        .map_err(|error| format!("读取子代理运行概览失败：{error:#}"))?;
        serde_json::to_value(overview).map_err(|error| format!("序列化子代理运行概览失败：{error}"))
    })
    .await
    .map_err(|error| format!("子代理运行概览任务异常退出：{error}"))?
}

pub async fn load_codey_config(state: &Arc<AppState>) -> Result<Value, String> {
    let runtime_running = state.runtime.lock().await.is_some();
    if !runtime_running && let Err(error) = prepare_routes_for_current_launch(state).await {
        if error.starts_with(USER_CONFIG_PARSE_ERROR_PREFIX) {
            return Err(error);
        }
        error_log::record_failure(
            "route_prepare_failed",
            "load_codey_config",
            error,
            json!({}),
        );
    }
    let imported = ensure_default_route_imported(state).await;
    let mut config = if imported {
        sync_provider_models_for_launch(state, true).await
    } else {
        state.config.read().await.clone()
    };
    if config.current_provider_snapshot.is_none() {
        let home = codex_home().to_path_buf();
        let channel_config = config.clone();
        let snapshot = tokio::task::spawn_blocking(move || {
            crate::codex_provider::current_provider_snapshot_for_config(&home, &channel_config)
        })
        .await
        .map_err(|error| format!("读取当前 Codex provider 快照的任务异常退出：{error}"))?
        .map_err(|error| format!("{USER_CONFIG_PARSE_ERROR_PREFIX}：{error:#}"))?;
        let _config_write_guard = state.config_write_lock.lock().await;
        let latest = state.config.read().await.clone();
        let mut next = latest.clone();
        let migration = next.migrate_current_provider_model_lists(&snapshot);
        if migration.changed() {
            next.settings_revision = latest.settings_revision.saturating_add(1);
            save_config_to_store(state, &next)
                .await
                .map_err(|error| format!("迁移模型清单失败，已保持原数据：{error}"))?;
        }
        next.attach_current_provider_snapshot(snapshot);
        *state.config.write().await = next.clone();
        config = next;
    }
    let startup_error = state.startup_error.read().await.clone();
    let provider_status = codex_provider::status_from_config(&config);
    let model_state = current_model_state_async(&config).await?;
    let fast_context_tools_status = current_fast_context_tools_status();
    let mut public_config = redacted_config(&config);
    public_config.fast_context_tools = embedded_fast_context_tools_enabled(
        public_config.fast_context_tools,
        &fast_context_tools_status,
    );
    Ok(json!({
        "config": public_config,
        "path": state.store.path().to_string_lossy(),
        "startupError": startup_error,
        "officialAccountAvailable": config.official_account_available_this_launch,
        "officialAccountStatus": config.official_account_status_this_launch,
        "providerStatus": provider_status,
        "currentProviderSnapshot": json_current_provider_snapshot(&config),
        "modelState": model_state,
        "fastContextToolsStatus": fast_context_tools_status,
    }))
}

pub(super) async fn ensure_default_route_imported(state: &Arc<AppState>) -> bool {
    let config = state.config.read().await.clone();
    if !config.local_router_enabled
        || !config.needs_initial_model_sync()
        || config.official_account_available_this_launch
    {
        return false;
    }
    let current_provider = match current_codex_provider_for_initial_import(&config).await {
        Ok(provider) => provider,
        Err(error) => {
            error_log::record_failure(
                "route_import_failed",
                "ensure_default_route_imported",
                error,
                json!({}),
            );
            return false;
        }
    };
    if current_provider.official {
        return false;
    }
    match sync_current_third_party_provider_state(state).await {
        Ok(status) => {
            if !status.changed {
                return false;
            }
            status.changed
        }
        Err(error) => {
            error_log::record_failure(
                "route_import_failed",
                "ensure_default_route_imported",
                error,
                json!({
                    "providerId": current_provider.id,
                    "providerName": current_provider.name,
                }),
            );
            false
        }
    }
}

async fn current_codex_provider_for_initial_import(
    config: &CodeyConfig,
) -> Result<codex_provider::CurrentProvider, String> {
    let home = codex_home().to_path_buf();
    let config = config.clone();
    tokio::task::spawn_blocking(move || codex_provider::current_provider_for_config(&home, &config))
        .await
        .map_err(|error| format!("读取当前 Codex provider 任务异常退出：{error}"))?
        .map_err(|error| format!("读取当前 Codex provider 失败：{error:#}"))
}

#[cfg(windows)]
async fn select_codex_app_directory() -> Result<Option<PathBuf>, String> {
    tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("选择 Codex 桌面应用安装目录（支持任意磁盘）")
            .pick_folder()
    })
    .await
    .map_err(|error| format!("打开 Codex 目录选择器失败：{error}"))
}

#[cfg(windows)]
fn validate_codex_app_path(path: &str) -> Result<PathBuf, String> {
    let selected = path.trim();
    if selected.is_empty() {
        return Err("请先选择 Codex 桌面应用所在目录".to_string());
    }

    let app_dir = normalize_codex_app_path_checked(Path::new(selected))
        .and_then(|app_dir| {
            codey_runtime_core::app_paths::validate_codex_app_dir(&app_dir)?;
            Ok(app_dir)
        })
        .map_err(|error| format!("{error:#}"))?;
    let executable = build_codex_executable(&app_dir);
    if !executable.is_file() {
        return Err(format!(
            "所选目录中没有可启动的 Codex 桌面应用（未找到 {}）",
            executable.display()
        ));
    }
    Ok(app_dir)
}

#[cfg(any(windows, test))]
fn refreshed_store_codex_app_path_to_persist(
    configured_app_path: &str,
    resolved_app_dir: &Path,
) -> Option<String> {
    let configured = configured_app_path.trim();
    if configured.is_empty() {
        return None;
    }
    let configured_package =
        codey_runtime_core::app_paths::packaged_selection_full_name(Path::new(configured))?;
    let resolved_package = codey_runtime_core::app_paths::packaged_app_full_name(resolved_app_dir)?;
    if configured_package.eq_ignore_ascii_case(&resolved_package)
        && Path::new(configured).try_exists().unwrap_or(false)
    {
        return None;
    }
    let updated = resolved_app_dir.to_string_lossy().to_string();
    (updated != configured).then_some(updated)
}

#[cfg(any(windows, test))]
async fn persist_refreshed_windows_codex_app_path(
    state: &AppState,
    expected_configured_path: &str,
    updated_app_path: String,
) {
    let _config_write_guard = state.config_write_lock.lock().await;
    let previous = state.config.read().await.clone();
    if previous.codex_app_path.trim() != expected_configured_path {
        return;
    }
    let mut next = previous;
    next.codex_app_path = updated_app_path;
    next.settings_revision = next.settings_revision.saturating_add(1);
    match save_config_to_store(state, &next).await {
        Ok(()) => {
            *state.config.write().await = next;
        }
        Err(error) => {
            eprintln!("保存刷新后的 Windows Store Codex 应用路径失败，继续本次启动：{error}");
        }
    }
}

#[cfg(windows)]
async fn ensure_windows_codex_app_path(state: &Arc<AppState>) -> Result<(), String> {
    let configured_app_path = state.config.read().await.codex_app_path.trim().to_string();
    let resolved = crate::launcher::find_configured_codex_app_dir(&configured_app_path)
        .await
        .map_err(|error| format!("检测 Codex 桌面应用目录失败：{error:#}"))?;
    if let Some(app_dir) = resolved {
        if let Some(updated) =
            refreshed_store_codex_app_path_to_persist(&configured_app_path, &app_dir)
        {
            persist_refreshed_windows_codex_app_path(state, &configured_app_path, updated).await;
        }
        return Ok(());
    }

    let Some(selected) = select_codex_app_directory().await? else {
        let error = if configured_app_path.is_empty() {
            CODEX_APP_NOT_FOUND_ERROR
        } else {
            CODEX_APP_PATH_INVALID_ERROR
        };
        return Err(format!("{error}；已取消选择安装目录"));
    };
    let app_dir = validate_codex_app_path(&selected.to_string_lossy())?;
    let _config_write_guard = state.config_write_lock.lock().await;
    let mut config = state.config.read().await.clone();
    config.codex_app_path = app_dir.to_string_lossy().to_string();
    config.settings_revision = config.settings_revision.saturating_add(1);
    save_config_to_store(state, &config)
        .await
        .map_err(|error| format!("保存 Codex 桌面应用目录失败：{error}"))?;
    *state.config.write().await = config;
    Ok(())
}

#[cfg(test)]
pub async fn save_codey_config(
    state: &Arc<AppState>,
    config_input: CodeyConfig,
) -> Result<Value, String> {
    save_codey_config_input(state, CodeyConfigSaveInput::complete(config_input)).await
}

struct CodeyConfigSaveInput {
    config: CodeyConfig,
    #[allow(dead_code)]
    supports_1m_context_present: bool,
    #[allow(dead_code)]
    model_context_present: bool,
    #[allow(dead_code)]
    route_request_log_present: bool,
    subagent_roles_present: bool,
    subagent_model_present: bool,
    subagent_reasoning_effort_present: bool,
}

#[cfg(test)]
impl CodeyConfigSaveInput {
    fn complete(config: CodeyConfig) -> Self {
        Self {
            config,
            supports_1m_context_present: true,
            model_context_present: true,
            route_request_log_present: true,
            subagent_roles_present: true,
            subagent_model_present: true,
            subagent_reasoning_effort_present: true,
        }
    }
}

fn codey_config_save_input(args: &Value) -> Result<CodeyConfigSaveInput, String> {
    let config_value = args
        .get("config")
        .cloned()
        .ok_or_else(|| "缺少参数：config".to_string())?;
    let fields = config_value
        .as_object()
        .ok_or_else(|| "参数 config 无效：必须是 object".to_string())?;
    let supports_1m_context_present = fields.contains_key("supports1MContextByProvider");
    let model_context_present = fields.contains_key("modelContextByProvider");
    let route_request_log_present = fields.contains_key("routeRequestLog");
    let subagent_roles_present = fields.contains_key("subagentRoles");
    let subagent_model_present = fields.contains_key("subagentModel");
    let subagent_reasoning_effort_present = fields.contains_key("subagentReasoningEffort");
    let config = serde_json::from_value(config_value)
        .map_err(|error| format!("参数 config 无效：{error}"))?;
    Ok(CodeyConfigSaveInput {
        config,
        supports_1m_context_present,
        model_context_present,
        route_request_log_present,
        subagent_roles_present,
        subagent_model_present,
        subagent_reasoning_effort_present,
    })
}

#[cfg(test)]
#[test]
fn legacy_misc_model_save_request_is_accepted() {
    let mut config = serde_json::to_value(CodeyConfig::default()).unwrap();
    config["miscModel"] = "missing-legacy-model".into();
    let input = codey_config_save_input(&serde_json::json!({ "config": config })).unwrap();
    let temp = tempfile::tempdir().unwrap();
    let store = ConfigStore::new(temp.path().join("config.json"));
    store.save(&input.config).unwrap();
    let saved = serde_json::to_value(store.load().unwrap()).unwrap();
    assert!(saved.get("miscModel").is_none());
}

async fn save_codey_config_input(
    state: &Arc<AppState>,
    config_input: CodeyConfigSaveInput,
) -> Result<Value, String> {
    let saved = {
        let _config_write_guard = state.config_write_lock.lock().await;
        let mut saved = save_codey_config_locked(state, config_input).await?;
        saved.config_apply = config_apply::enqueue(state, saved.reconcile_subagent_config);
        Ok::<_, String>(saved)
    }?;
    finish_codey_config_save(state, saved).await
}

struct SavedCodeyConfig {
    config_apply: Value,
    config: CodeyConfig,
    reconcile_subagent_config: bool,
    fast_context_tools_status: FastContextToolsStatus,
}

async fn save_codey_config_locked(
    state: &Arc<AppState>,
    input: CodeyConfigSaveInput,
) -> Result<SavedCodeyConfig, String> {
    let CodeyConfigSaveInput {
        config: mut config_input,
        supports_1m_context_present: _,
        model_context_present: _,
        route_request_log_present: _,
        subagent_roles_present,
        subagent_model_present,
        subagent_reasoning_effort_present,
    } = input;
    let previous = state.config.read().await.clone();
    if config_input.settings_revision != previous.settings_revision {
        return Err("Codey 设置已被其他操作更新，请关闭后重新打开设置页面再保存".to_string());
    }
    let mut config = previous.clone();
    config.local_router_enabled = false;
    config_input
        .webhook
        .merge_redacted_secrets(&previous.webhook);
    config_input.webhook.validate()?;
    config.webhook = config_input.webhook;
    config_input
        .prompt_optimization
        .merge_redacted_secrets(&previous.prompt_optimization);
    config_input.prompt_optimization.validate()?;
    config.prompt_optimization = config_input.prompt_optimization;
    config.codex_app_path = config_input.codex_app_path;
    config.user_scripts = config_input.user_scripts;
    config.slim_codex_pet = config_input.slim_codex_pet;
    config.gpu_launch_mode = config_input.gpu_launch_mode;
    let codex_launch_proxy = config_input.codex_launch_proxy.trim();
    if !codex_launch_proxy.is_empty() {
        crate::config::validate_codex_launch_proxy(codex_launch_proxy)?;
    }
    config.codex_launch_proxy = codex_launch_proxy.to_string();
    let fast_context_tools_status = current_fast_context_tools_status();
    config.fast_context_tools = embedded_fast_context_tools_enabled(
        config_input.fast_context_tools,
        &fast_context_tools_status,
    );
    config.subagent_optimization = config_input.subagent_optimization;
    config.scope_guard = config_input.scope_guard;
    let mut explicitly_configured_subagent_models = Vec::new();
    let default_role_supplied = subagent_roles_present
        && !config_input.subagent_roles.is_empty()
        && config_input
            .subagent_roles
            .contains_key(SUBAGENT_ROLE_DEFAULT);
    if subagent_roles_present && !config_input.subagent_roles.is_empty() {
        for (role, selection) in config_input.subagent_roles {
            if SUBAGENT_ROLE_IDS.contains(&role.as_str()) {
                let selection_changed = config.subagent_roles.get(&role).is_none_or(|previous| {
                    previous.enabled != selection.enabled
                        || !model_id::equal(&previous.model, &selection.model)
                        || !previous
                            .reasoning_effort
                            .trim()
                            .eq_ignore_ascii_case(selection.reasoning_effort.trim())
                });
                if selection_changed {
                    explicitly_configured_subagent_models.push(selection.model.clone());
                }
                config.subagent_roles.insert(role, selection);
            }
        }
    }
    if !default_role_supplied && (subagent_model_present || subagent_reasoning_effort_present) {
        let fallback_model = config.subagent_model.clone();
        let fallback_effort = config.subagent_reasoning_effort.clone();
        let default_role = config
            .subagent_roles
            .entry(SUBAGENT_ROLE_DEFAULT.to_string())
            .or_insert_with(|| {
                SubagentRoleConfig::new(fallback_model.clone(), fallback_effort.clone())
            });
        if subagent_model_present {
            default_role.model = config_input.subagent_model;
        }
        if subagent_reasoning_effort_present {
            default_role.reasoning_effort = config_input.subagent_reasoning_effort;
        }
        let default_changed = !model_id::equal(&fallback_model, &default_role.model)
            || !fallback_effort
                .trim()
                .eq_ignore_ascii_case(default_role.reasoning_effort.trim());
        if default_changed {
            explicitly_configured_subagent_models.push(default_role.model.clone());
        }
    }
    config.hide_full_access_warning = config_input.hide_full_access_warning;
    config.show_account_usage_in_header = config_input.show_account_usage_in_header;
    config.quota_unlock_enabled = config_input.quota_unlock_enabled;
    config.cache_valid_minutes = config_input.cache_valid_minutes;
    let mut config = config.normalize();
    config.remember_current_provider_official_model_support(explicitly_configured_subagent_models);
    config = config.normalize();
    if config.subagent_optimization
        && let Ok(model_state) = current_model_state_async(&config).await
    {
        subagent_policy::reconcile_with_model_state(&mut config, Some(&model_state));
        config = config.normalize();
    }
    // Codex reads each registered role config_file again when spawning a child.
    // Check the Codey-owned runtime files on every save while the policy stays
    // enabled, even when the in-memory role summary did not change. Enabling or
    // disabling still requires a restart to register/unregister tools and hooks.
    let reconcile_subagent_config = should_reconcile_runtime_subagent_config(&previous, &config);
    config.settings_revision = previous.settings_revision.saturating_add(1);
    save_config_to_store(state, &config).await?;
    *state.config.write().await = config.clone();
    Ok(SavedCodeyConfig {
        config_apply: Value::Null,
        config,
        reconcile_subagent_config,
        fast_context_tools_status,
    })
}

fn current_fast_context_tools_status() -> FastContextToolsStatus {
    fast_context_tools_status_or_blocked(fast_context_tools_status(codex_home()))
}

fn fast_context_tools_status_or_blocked<E>(
    status: Result<FastContextToolsStatus, E>,
) -> FastContextToolsStatus {
    status.unwrap_or(FastContextToolsStatus {
        user_configured: false,
        detection_failed: true,
        server_id: None,
    })
}

fn embedded_fast_context_tools_enabled(requested: bool, status: &FastContextToolsStatus) -> bool {
    requested && !status.user_configured && !status.detection_failed
}

async fn finish_codey_config_save(
    state: &Arc<AppState>,
    saved: SavedCodeyConfig,
) -> Result<Value, String> {
    let model_state = current_model_state_async(&saved.config).await?;
    let model_hot_reload = models::ModelHotReloadOutcome {
        config_apply: Some(saved.config_apply),
        ..Default::default()
    };
    let subagent_hot_reload = SubagentHotReloadOutcome::default();
    let route_request_log_hot_reload = RouteRequestLogHotReloadOutcome::default();
    let restart_required = runtime_config_requires_restart(state, &saved.config).await;
    let subagent_config_hot_reloaded = false;
    let subagent_config_repaired = false;
    let subagent_config_health = subagent_hot_reload.health();
    let subagent_config_repair_reasons = subagent_hot_reload.repair_reasons();
    let subagent_config_hot_reload_error = subagent_hot_reload.error();
    let provider_status = codex_provider::status_from_config(&saved.config);
    let public_config = redacted_config(&saved.config);
    Ok(model_hot_reload.add_to_response(json!({
        "status":"ok",
        "config":public_config,
        "providerStatus":provider_status,
        "currentProviderSnapshot": json_current_provider_snapshot(&saved.config),
        "modelState":model_state,
        "fastContextToolsStatus":saved.fast_context_tools_status,
        "restartRequired":restart_required,
        "subagentConfigHotReloaded":subagent_config_hot_reloaded,
        "subagentConfigRepaired":subagent_config_repaired,
        "subagentConfigHealth":subagent_config_health,
        "subagentConfigRepairReasons":subagent_config_repair_reasons,
        "subagentConfigHotReloadError":subagent_config_hot_reload_error,
        "routeRequestLogHotReloaded":false,
        "routeRequestLogHealth":route_request_log_hot_reload.health(),
        "routeRequestLogHotReloadError":route_request_log_hot_reload.error(),
    })))
}

fn subagent_hot_reload_commit_is_current(
    shutting_down: bool,
    restart_in_progress: bool,
    captured_generation: u64,
    current_generation: u64,
    same_runtime: bool,
    config_matches: bool,
    has_startup_error: bool,
) -> bool {
    !shutting_down
        && !restart_in_progress
        && captured_generation == current_generation
        && same_runtime
        && config_matches
        && !has_startup_error
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum RouteRequestLogHotReloadStatus {
    #[default]
    NotApplicable,
    Superseded,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct RouteRequestLogHotReloadOutcome {
    status: RouteRequestLogHotReloadStatus,
    error: Option<String>,
}

impl RouteRequestLogHotReloadOutcome {
    fn superseded(error: impl Into<String>) -> Self {
        Self {
            status: RouteRequestLogHotReloadStatus::Superseded,
            error: Some(error.into()),
        }
    }

    fn health(&self) -> &'static str {
        match self.status {
            RouteRequestLogHotReloadStatus::NotApplicable => "not_applicable",
            RouteRequestLogHotReloadStatus::Superseded => "superseded",
        }
    }

    fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
}

async fn hot_reload_runtime_request_log_locked(
    state: &Arc<AppState>,
    config: &CodeyConfig,
) -> RouteRequestLogHotReloadOutcome {
    let desired = config.route_request_log.clone();
    let _config_commit_guard = state.config_write_lock.lock().await;
    let current_config = state.config.read().await.clone();
    if current_config.route_request_log != desired
        || current_config.local_router_enabled != config.local_router_enabled
    {
        return RouteRequestLogHotReloadOutcome::superseded(
            "Codey 设置在请求日志热更新前已被更新；已跳过过期配置",
        );
    }
    let Some(runtime) = state.runtime.lock().await.clone() else {
        return RouteRequestLogHotReloadOutcome::default();
    };
    if !runtime.applied_config.local_router_enabled || !current_config.local_router_enabled {
        return RouteRequestLogHotReloadOutcome::default();
    }
    let runtime_generation = state.runtime_generation.load(Ordering::Acquire);
    let current_runtime = state.runtime.lock().await.clone();
    let same_runtime = current_runtime
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &runtime));
    if state.is_shutting_down()
        || state.restart_in_progress.load(Ordering::Acquire)
        || runtime_generation != state.runtime_generation.load(Ordering::Acquire)
        || !same_runtime
        || state.startup_error.read().await.is_some()
    {
        return RouteRequestLogHotReloadOutcome::superseded(
            "Codex 运行时在请求日志热更新前发生变化；已跳过过期配置",
        );
    }

    RouteRequestLogHotReloadOutcome::default()
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SubagentHotReloadStatus {
    #[default]
    NotApplicable,
    Unchanged,
    Applied,
    Repaired,
    PendingRestart,
    Superseded,
    Failed,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct SubagentHotReloadOutcome {
    status: SubagentHotReloadStatus,
    error: Option<String>,
    repair_reasons: Vec<String>,
}

impl SubagentHotReloadOutcome {
    fn pending_restart(error: impl Into<String>) -> Self {
        Self {
            status: SubagentHotReloadStatus::PendingRestart,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    fn unchanged() -> Self {
        Self {
            status: SubagentHotReloadStatus::Unchanged,
            ..Self::default()
        }
    }

    fn applied(repaired: bool, repair_reasons: Vec<String>) -> Self {
        Self {
            status: if repaired {
                SubagentHotReloadStatus::Repaired
            } else {
                SubagentHotReloadStatus::Applied
            },
            repair_reasons,
            ..Self::default()
        }
    }

    fn superseded(error: impl Into<String>) -> Self {
        Self {
            status: SubagentHotReloadStatus::Superseded,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    fn failed(error: impl Into<String>) -> Self {
        Self {
            status: SubagentHotReloadStatus::Failed,
            error: Some(error.into()),
            ..Self::default()
        }
    }

    pub(super) fn reloaded(&self) -> bool {
        matches!(
            self.status,
            SubagentHotReloadStatus::Applied | SubagentHotReloadStatus::Repaired
        )
    }

    pub(super) fn repaired(&self) -> bool {
        self.status == SubagentHotReloadStatus::Repaired
    }

    pub(super) fn requires_restart(&self) -> bool {
        self.status == SubagentHotReloadStatus::PendingRestart
    }

    pub(super) fn health(&self) -> &'static str {
        match self.status {
            SubagentHotReloadStatus::NotApplicable => "not_applicable",
            SubagentHotReloadStatus::Unchanged => "healthy",
            SubagentHotReloadStatus::Applied => "applied",
            SubagentHotReloadStatus::Repaired => "repaired",
            SubagentHotReloadStatus::PendingRestart => "pending_restart",
            SubagentHotReloadStatus::Superseded => "superseded",
            SubagentHotReloadStatus::Failed => "failed",
        }
    }

    pub(super) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub(super) fn repair_reasons(&self) -> &[String] {
        &self.repair_reasons
    }
}

fn should_reconcile_runtime_subagent_config(previous: &CodeyConfig, current: &CodeyConfig) -> bool {
    previous.subagent_optimization && current.subagent_optimization
}

#[cfg(test)]
pub(super) async fn hot_reload_runtime_subagent_config(
    state: &Arc<AppState>,
    config: &CodeyConfig,
) -> SubagentHotReloadOutcome {
    let _operation = state.runtime_operation.lock().await;
    let outcome = hot_reload_runtime_subagent_config_locked(state, config).await;
    if outcome.status == SubagentHotReloadStatus::Superseded {
        let _commit = state.config_write_lock.lock().await;
        config_apply::enqueue(state, true);
    }
    outcome
}

async fn hot_reload_runtime_subagent_config_locked(
    state: &Arc<AppState>,
    config: &CodeyConfig,
) -> SubagentHotReloadOutcome {
    let desired_config = RuntimeSubagentConfig::from_config(config);

    // 后台应用持有生命周期锁，文件写入期间允许保存新设置。
    let _config_commit_guard = state.config_write_lock.lock().await;
    let current_config = state.config.read().await.clone();
    let config_matches = current_config.subagent_optimization
        && RuntimeSubagentConfig::from_config(&current_config) == desired_config
        && current_config.fast_context_tools == config.fast_context_tools;
    if !config_matches {
        return SubagentHotReloadOutcome::superseded(
            "Codey 设置在子代理配置热更新前已被更新；已跳过过期配置",
        );
    }
    let Some(runtime) = state.runtime.lock().await.clone() else {
        return SubagentHotReloadOutcome::default();
    };
    if !runtime.supports_subagent_config_hot_reload(&current_config) {
        return SubagentHotReloadOutcome::default();
    }
    let applied_config_changed =
        runtime.applied_subagent_config().await.as_ref() != &desired_config;
    let runtime_generation = state.runtime_generation.load(Ordering::Acquire);
    let current_runtime = state.runtime.lock().await.clone();
    let same_runtime = current_runtime
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, &runtime));
    let current_generation = state.runtime_generation.load(Ordering::Acquire);
    let has_startup_error = state.startup_error.read().await.is_some();
    if !subagent_hot_reload_commit_is_current(
        state.is_shutting_down(),
        state.restart_in_progress.load(Ordering::Acquire),
        runtime_generation,
        current_generation,
        same_runtime,
        config_matches,
        has_startup_error,
    ) {
        return SubagentHotReloadOutcome::superseded(
            "Codex 运行时在子代理配置热更新前发生变化；已跳过过期配置",
        );
    }

    let runtime_config = current_config.clone();
    drop(_config_commit_guard);
    #[cfg(test)]
    let reconcile = state.slow_apply_test.subagents.clone();
    let result = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(reconcile) = reconcile {
            return reconcile(&runtime_config);
        }
        reconcile_runtime_subagent_roles(&runtime_config)
    })
    .await
    .map_err(|error| anyhow::anyhow!("子代理运行时文件更新任务异常退出：{error}"))
    .and_then(std::convert::identity);
    match result {
        Ok(report) => {
            let _config_commit_guard = state.config_write_lock.lock().await;
            let latest_config = state.config.read().await.clone();
            let config_matches = latest_config.subagent_optimization
                && RuntimeSubagentConfig::from_config(&latest_config) == desired_config
                && latest_config.fast_context_tools == config.fast_context_tools;
            let current_runtime = state.runtime.lock().await.clone();
            let same_runtime = current_runtime
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &runtime));
            let current_generation = state.runtime_generation.load(Ordering::Acquire);
            let has_startup_error = state.startup_error.read().await.is_some();
            if !subagent_hot_reload_commit_is_current(
                state.is_shutting_down(),
                state.restart_in_progress.load(Ordering::Acquire),
                runtime_generation,
                current_generation,
                same_runtime,
                config_matches,
                has_startup_error,
            ) {
                return SubagentHotReloadOutcome::superseded(
                    "子代理热更新期间配置或运行时已变化；等待最新配置应用",
                );
            }
            runtime.mark_subagent_config_applied(&current_config).await;
            if !report.repaired && !applied_config_changed {
                return SubagentHotReloadOutcome::unchanged();
            }
            SubagentHotReloadOutcome::applied(
                report.repaired,
                report
                    .reasons
                    .into_iter()
                    .map(|reason| reason.as_str().to_string())
                    .collect(),
            )
        }
        Err(error) => {
            if error.is::<crate::codex_config::SubagentRoleRegistrationChanged>() {
                runtime
                    .mark_subagent_config_requires_restart(&current_config)
                    .await;
                return SubagentHotReloadOutcome::pending_restart(error.to_string());
            }
            let error = format!("{error:#}");
            error_log::record_failure(
                "patch_verification_failed",
                "reconcile_subagent_runtime_files",
                error.clone(),
                json!({
                    "roleCount": config.subagent_roles.len(),
                }),
            );
            SubagentHotReloadOutcome::failed(error)
        }
    }
}

#[cfg(test)]
mod subagent_hot_reload_commit_tests;

pub(super) fn json_current_provider_snapshot(config: &CodeyConfig) -> Value {
    config
        .current_provider_snapshot
        .as_ref()
        .and_then(|snapshot| serde_json::to_value(snapshot).ok())
        .unwrap_or(Value::Null)
}

fn redacted_config(config: &CodeyConfig) -> CodeyConfig {
    redacted_config_at(config, codex_home(), &|name| std::env::var(name).ok())
}

fn redacted_config_at(
    config: &CodeyConfig,
    codex_home: &Path,
    env: &impl Fn(&str) -> Option<String>,
) -> CodeyConfig {
    let mut public = config.clone();
    public.webhook.url.clear();
    for channel in &mut public.webhook.channels {
        channel.url_configured = !channel.url.trim().is_empty();
        if channel.kind != crate::notifications::NotificationChannelKind::Ntfy {
            channel.url.clear();
        }
        channel.bot_token_configured = !channel.bot_token.trim().is_empty();
        channel.bot_token.clear();
        channel.context_token_configured = !channel.context_token.trim().is_empty();
        channel.context_token.clear();
        channel.get_updates_buf.clear();
    }
    let api_key_configured = !config.prompt_optimization.api_key.trim().is_empty();
    public.prompt_optimization.api_key_configured = api_key_configured;
    public.prompt_optimization.api_key.clear();
    let overlay = prompt_optimization::current_prompt_optimization_overlay(codex_home, config, env);
    let official_login_available = prompt_optimization::official_login_available(codex_home);
    prompt_optimization::apply_prompt_optimization_overlay(
        &mut public.prompt_optimization,
        overlay.as_ref(),
        official_login_available,
    );
    public
}

async fn account_usage_snapshot(state: &Arc<AppState>) -> Value {
    let show_account_usage_in_header = {
        let config = state.config.read().await;
        config.show_account_usage_in_header
    };
    let home = codex_home();
    match account_usage::account_usage_preflight(
        show_account_usage_in_header,
        &home.join("auth.json"),
    ) {
        account_usage::AccountUsagePreflight::Disabled => json!({"status": "disabled"}),
        account_usage::AccountUsagePreflight::Unavailable { reason, message } => json!({
            "status": "unavailable",
            "reason": reason,
            "message": message,
        }),
        account_usage::AccountUsagePreflight::Ready => {
            let mut cache = state.account_usage_cache.lock().await;
            account_usage::query_snapshot(&mut cache, home, false).await
        }
    }
}

#[cfg(test)]
fn config_requires_restart(applied: &CodeyConfig, current: &CodeyConfig) -> bool {
    config_requires_restart_with_route_status(
        provider_route_requires_restart(applied, current),
        applied,
        current,
    )
}

// 仅比较当前进程无法热更新的配置，热更新是否送达由应用结果处理。
pub(super) fn config_requires_restart_with_route_status(
    provider_route_restart_required: bool,
    applied: &CodeyConfig,
    current: &CodeyConfig,
) -> bool {
    provider_route_restart_required
        || applied.selected_channel_id != current.selected_channel_id
        || applied.selected_channel_id.as_ref().is_some_and(|id| {
            applied.default_models_by_channel.get(id) != current.default_models_by_channel.get(id)
        })
        || applied.codex_app_path != current.codex_app_path
        || applied.user_scripts != current.user_scripts
        || applied.slim_codex_pet != current.slim_codex_pet
        || applied.quota_unlock_enabled != current.quota_unlock_enabled
        || applied.gpu_launch_mode != current.gpu_launch_mode
        || applied.codex_launch_proxy != current.codex_launch_proxy
        || applied.fast_context_tools != current.fast_context_tools
        || applied.subagent_optimization != current.subagent_optimization
        || applied.scope_guard != current.scope_guard
}

pub(super) fn provider_route_restart_required_for_runtime(
    applied: &CodeyConfig,
    current: &CodeyConfig,
) -> bool {
    !runtime_supports_current_routes_for_hot_reload(applied, current)
        || official_route_snapshots(applied) != official_route_snapshots(current)
        || websocket_transport_requires_restart(applied, current)
        || native_web_search_capability_requires_restart(applied, current)
        || remote_compaction_transport_requires_restart(applied, current)
}

#[cfg(test)]
fn model_catalog_config_for_runtime<'a>(
    current: &'a CodeyConfig,
    runtime_applied: Option<&'a CodeyConfig>,
) -> &'a CodeyConfig {
    runtime_applied
        .filter(|applied| provider_route_requires_restart(applied, current))
        .unwrap_or(current)
}

fn runtime_requires_restart(
    runtime: &CodeyRuntime,
    pending_subagent: Option<&RuntimeSubagentConfig>,
    current: &CodeyConfig,
) -> bool {
    config_requires_restart_with_route_status(
        provider_route_restart_required_for_runtime(&runtime.applied_config, current),
        &runtime.applied_config,
        current,
    ) || (current.subagent_optimization
        && pending_subagent
            .is_some_and(|pending| pending == &RuntimeSubagentConfig::from_config(current)))
}

async fn runtime_config_requires_restart(state: &Arc<AppState>, current: &CodeyConfig) -> bool {
    let runtime = state.runtime.lock().await.clone();
    let Some(runtime) = runtime else {
        return false;
    };
    let pending_subagent = runtime.subagent_restart_config().await;
    runtime_requires_restart(&runtime, pending_subagent.as_ref(), current)
}

#[cfg(test)]
mod restart_tests;

/// The composer cache timer counts from the latest model response recorded in
/// the thread's rollout, so a page refresh or a turn sent from another window
/// still lands on the right time.
async fn last_model_request(state: &Arc<AppState>, payload: &Value) -> Value {
    let session_id = match bridge_id(payload, "sessionId") {
        Ok(id) => id.trim().to_owned(),
        Err(error) => return invalid_bridge_argument(error),
    };
    if session_id.is_empty() {
        return api_error_message("缺少会话 ID");
    }
    let home = codex_home();
    let rollout = match with_session_metadata_cache(state, "查找会话记录", move |cache| {
        cache.resolve_rollout_path(home, &session_id)
    })
    .await
    {
        Ok(rollout) => rollout,
        Err(error) => return api_error_message(error),
    };
    // "no-rollout" is final for this thread; "no-usage" may be a line that is
    // still being written, so the page retries only that case.
    let Some(rollout) = rollout else {
        return json!({"status":"ok", "found": false, "reason": "no-rollout"});
    };
    blocking_value("读取会话最近请求", move || {
        let request = crate::rollout_last_request::last_model_request(&rollout)?;
        Ok(match request {
            Some(request) => json!({"status":"ok", "found": true, "request": request}),
            None => json!({"status":"ok", "found": false, "reason": "no-usage"}),
        })
    })
    .await
}

async fn conversation_stats(state: &Arc<AppState>, payload: &Value) -> Value {
    if payload.get("sessionId").is_none() && payload.get("threadId").is_some() {
        return invalid_bridge_argument("/session/stats 需要 sessionId，收到 threadId");
    }
    let session_id = match bridge_id(payload, "sessionId") {
        Ok(id) => crate::session_metadata::normalize_session_id(&id).to_owned(),
        Err(error) => return invalid_bridge_argument(error),
    };
    if session_id.is_empty() {
        return api_error_message("会话 ID 缺失");
    }
    #[cfg(not(test))]
    let home = codex_home().to_path_buf();
    #[cfg(test)]
    let home = state
        .stats_codex_home
        .clone()
        .expect("对话用量测试必须指定临时目录");
    let lookup_id = session_id.clone();
    let rollout = match with_session_metadata_cache(state, "查找会话记录", move |cache| {
        cache.resolve_rollout_path(&home, &lookup_id)
    })
    .await
    {
        Ok(rollout) => rollout,
        Err(error) => return api_error_message(error),
    };
    blocking_value("读取对话用量", move || {
        let stats = rollout
            .as_deref()
            .map(|path| crate::conversation_stats::snapshot(path, &session_id))
            .transpose()?;
        Ok(json!({"status":"ok", "stats":stats}))
    })
    .await
}

async fn cache_session_titles(state: &Arc<AppState>, payload: &Value) -> Value {
    const MAX_TITLES: usize = 4096;
    let Some(titles) = payload.get("titles").and_then(Value::as_array) else {
        return invalid_bridge_argument("titles 必须是数组");
    };
    if titles.len() > MAX_TITLES {
        return invalid_bridge_argument(format!("titles 一次最多同步 {MAX_TITLES} 条"));
    }
    let mut updates = HashMap::with_capacity(titles.len());
    for (index, item) in titles.iter().enumerate() {
        let Some(id) = item
            .get("sessionId")
            .and_then(Value::as_str)
            .map(crate::session_metadata::normalize_session_id)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return invalid_bridge_argument(format!("titles[{index}].sessionId 必须是非空字符串"));
        };
        let Some(title) = item
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return invalid_bridge_argument(format!("titles[{index}].title 必须是非空字符串"));
        };
        updates.insert(id, title);
    }
    let mut cached = state.session_titles.write().await;
    if cached.len()
        + updates
            .keys()
            .filter(|key| !cached.contains_key(**key))
            .count()
        > MAX_TITLES
    {
        cached.clear();
    }
    cached.extend(
        updates
            .into_iter()
            .map(|(id, title)| (id.to_owned(), title.to_owned())),
    );
    json!({"status":"ok"})
}

async fn delete_selected_messages<F>(
    home: PathBuf,
    payload: Value,
    schedule_restart: impl FnOnce() -> F,
) -> Result<Value, String>
where
    F: std::future::Future<Output = Result<Value, String>>,
{
    let (session_id, message_ids) = match (
        bridge_id(&payload, "sessionId"),
        bridge_string_array(&payload, "messageIds", usize::MAX),
    ) {
        (Ok(session_id), Ok(message_ids)) => (session_id, message_ids),
        (Err(error), _) | (_, Err(error)) => return Ok(invalid_bridge_argument(error)),
    };
    if crate::session_metadata::normalize_session_id(&session_id).is_empty()
        || message_ids.is_empty()
    {
        return Ok(invalid_bridge_argument("sessionId 和 messageIds 不能为空"));
    }
    // 时间戳查询允许跳过空白项。删除请求必须保留并校验每一项。
    if payload["messageIds"].as_array().map(Vec::len) != Some(message_ids.len())
        || message_ids
            .iter()
            .any(|id| !crate::message_delete::is_valid_message_delete_id(id))
    {
        return Ok(invalid_bridge_argument(
            "messageIds 包含无效的消息或轮次 ID",
        ));
    }
    let restart_codex = payload.get("restartCodex").and_then(Value::as_bool) == Some(true);
    let requested_count = message_ids.len();
    let result = tokio::task::spawn_blocking(move || {
        delete_messages_persistently(&home, &session_id, &message_ids)
    })
    .await
    .map_err(|error| format!("消息删除任务异常退出：{error}"))?
    .map_err(|error| error.to_string())?;
    if restart_codex
        && requested_count > 0
        && result.deleted == requested_count
        && result.unsupported_databases.is_empty()
    {
        schedule_restart()
            .await
            .map_err(|error| format!("消息已永久删除，但无法重启 Codex：{error}"))?;
    }
    serde_json::to_value(result).map_err(|error| error.to_string())
}

pub async fn delete_session_record(
    state: &Arc<AppState>,
    session_id: String,
    title: String,
) -> Result<Value, String> {
    let home = codex_home();
    let result = tokio::task::spawn_blocking(move || {
        session_delete::delete_session(home, &session_id, &title)
    })
    .await
    .map_err(|error| format!("会话删除任务异常退出：{error}"))?
    .map_err(|error| error.to_string())?;
    let normalized_session_id = result.session_id.trim_start_matches("local:").to_string();
    state
        .session_titles
        .write()
        .await
        .remove(&normalized_session_id);
    Ok(json!({
        "status": "ok",
        "deleted": true,
        "sessionId": normalized_session_id,
        "message": result.message,
    }))
}

fn argument<T: DeserializeOwned>(args: &Value, name: &str) -> Result<T, String> {
    serde_json::from_value(
        args.get(name)
            .cloned()
            .ok_or_else(|| format!("缺少参数：{name}"))?,
    )
    .map_err(|error| format!("参数 {name} 无效：{error}"))
}

fn optional_argument<T: DeserializeOwned>(args: &Value, name: &str) -> Result<Option<T>, String> {
    args.get(name)
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("参数 {name} 无效：{error}"))
}

fn string_argument(args: &Value, name: &str) -> Result<String, String> {
    args.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| format!("缺少参数：{name}"))
}

fn api_error_message(error: impl ToString) -> Value {
    json!({"status":"failed","message":error.to_string()})
}

async fn blocking_value<T, F>(operation: &str, task: F) -> Value
where
    T: Serialize + Send + 'static,
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
{
    let operation = operation.to_string();
    let task_operation = operation.clone();
    match tokio::task::spawn_blocking(move || {
        task().and_then(|result| {
            serde_json::to_value(result)
                .map_err(|error| anyhow::anyhow!("{task_operation}结果序列化失败：{error}"))
        })
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => api_error_message(error),
        Err(error) => api_error_message(format!("{operation}任务异常退出：{error}")),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod slow_apply_tests;
