use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ConfigApplyStatus {
    #[default]
    None,
    Pending {
        revision: u64,
    },
    Saved {
        revision: u64,
    },
    Applied {
        revision: u64,
    },
    RestartRequired {
        revision: u64,
    },
    Failed {
        revision: u64,
        error: String,
    },
}

impl ConfigApplyStatus {
    fn to_value(&self) -> Value {
        match self {
            Self::None => Value::Null,
            Self::Pending { revision } => json!({ "revision": revision, "state": "pending" }),
            Self::Saved { revision } => json!({ "revision": revision, "state": "saved" }),
            Self::Applied { revision } => json!({ "revision": revision, "state": "applied" }),
            Self::RestartRequired { revision } => {
                json!({ "revision": revision, "state": "restart_required" })
            }
            Self::Failed { revision, error } => {
                json!({ "revision": revision, "state": "failed", "error": error })
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ApplyQueue {
    revision: u64,
    running: bool,
    reconcile: bool,
    status: ConfigApplyStatus,
}

impl ApplyQueue {
    fn advance_to_pending(&mut self) {
        self.revision += 1;
        self.status = ConfigApplyStatus::Pending {
            revision: self.revision,
        };
    }
}

pub(super) fn supersede_running(state: &AppState) {
    let mut queue = state.config_apply.lock().unwrap_or_else(|e| e.into_inner());
    if queue.running {
        queue.advance_to_pending();
    }
}

fn is_current_revision(state: &AppState, revision: u64) -> bool {
    state
        .config_apply
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .revision
        == revision
}

pub(super) fn status(state: &AppState) -> Value {
    state
        .config_apply
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .status
        .to_value()
}

pub(super) async fn confirm_launch(state: &AppState, launched_config: &CodeyConfig) {
    let _commit = state.config_write_lock.lock().await;
    if *state.config.read().await != *launched_config {
        return;
    }
    let mut queue = state.config_apply.lock().unwrap_or_else(|e| e.into_inner());
    if !queue.running
        && !matches!(
            queue.status,
            ConfigApplyStatus::None | ConfigApplyStatus::Applied { .. }
        )
    {
        queue.revision += 1;
        queue.status = ConfigApplyStatus::Applied {
            revision: queue.revision,
        };
    }
}

// 调用方持有配置写锁，版本号遵循保存顺序。
pub(super) fn enqueue(state: &Arc<AppState>, reconcile: bool) -> Value {
    let mut queue = state.config_apply.lock().unwrap_or_else(|e| e.into_inner());
    queue.advance_to_pending();
    queue.reconcile |= reconcile;
    if !queue.running {
        if let Some(handle) = state.runtime_handle.as_ref() {
            queue.running = true;
            let state = state.clone();
            handle.spawn(async move { run(state).await });
        } else {
            queue.status = ConfigApplyStatus::Failed {
                revision: queue.revision,
                error: "配置已保存，后台应用服务不可用，请重启 Codey".into(),
            };
        }
    }
    queue.status.to_value()
}

// 每次在生命周期锁内读取最新配置，旧任务只能补做，不能发布新版状态。
async fn run(state: Arc<AppState>) {
    loop {
        let restart_settled = state.restart_settled.notified();
        tokio::pin!(restart_settled);
        restart_settled.as_mut().enable();
        let _lifecycle = state.runtime_operation.lock().await;
        if state.restart_in_progress.load(Ordering::Acquire) && !state.is_shutting_down() {
            drop(_lifecycle);
            restart_settled.await;
            continue;
        }
        let (revision, reconcile, mut config) = {
            let _commit = state.config_write_lock.lock().await;
            let config = state.config.read().await.clone();
            let mut queue = state.config_apply.lock().unwrap_or_else(|e| e.into_inner());
            (queue.revision, std::mem::take(&mut queue.reconcile), config)
        };
        let result = apply(&state, revision, &config, reconcile).await;
        let _commit = state.config_write_lock.lock().await;
        let current = state.config.read().await;
        let mut queue = state.config_apply.lock().unwrap_or_else(|e| e.into_inner());
        if queue.revision == revision {
            // The notification poller saves its cursor and context without
            // changing settings_revision. User edits to notifications advance it.
            config.webhook.clone_from(&current.webhook);
            if *current == config {
                queue.status = result;
                queue.running = false;
                return;
            }
            // Some commands persist configuration without enqueueing an apply.
            // Publish a new pending revision before retrying their configuration.
            queue.advance_to_pending();
        }
        // An older apply may already have changed role files without publishing
        // its in-memory state. Reconcile even if the new roles match that state.
        queue.reconcile |= reconcile || config.subagent_optimization;
    }
}

async fn apply(
    state: &Arc<AppState>,
    revision: u64,
    config: &CodeyConfig,
    reconcile: bool,
) -> ConfigApplyStatus {
    if state.is_shutting_down() {
        return ConfigApplyStatus::Saved { revision };
    }
    sync_waiting_webhook_watcher(state).await;
    sync_wechat_claw_service(state).await;
    let Some(runtime) = state.runtime.lock().await.clone() else {
        return ConfigApplyStatus::Saved { revision };
    };
    if !is_current_revision(state, revision) {
        return ConfigApplyStatus::Pending { revision };
    }
    let models = models::hot_reload_runtime_models_locked(state, Some(config)).await;
    if !is_current_revision(state, revision) {
        return ConfigApplyStatus::Pending { revision };
    }
    let logs = hot_reload_runtime_request_log_locked(state, config).await;
    if !is_current_revision(state, revision) {
        return ConfigApplyStatus::Pending { revision };
    }
    let subagents = if config.subagent_optimization
        && (reconcile
            || runtime.applied_subagent_config().await.as_ref()
                != &RuntimeSubagentConfig::from_config(config))
    {
        hot_reload_runtime_subagent_config_locked(state, config).await
    } else {
        SubagentHotReloadOutcome::default()
    };
    if !is_current_revision(state, revision) {
        return ConfigApplyStatus::Pending { revision };
    }
    if let Some(error) = models
        .error
        .as_deref()
        .or(logs.error())
        .or_else(|| subagents.error())
    {
        error_log::record_failure(
            "config_apply_failed",
            "apply_saved_config",
            error.to_string(),
            json!({ "revision": revision }),
        );
        return ConfigApplyStatus::Failed {
            revision,
            error: error.to_owned(),
        };
    }
    if subagents.requires_restart() || runtime_config_requires_restart(state, config).await {
        return ConfigApplyStatus::RestartRequired { revision };
    }
    let models = runtime.applied_model_config().await;
    let subagents = runtime.applied_subagent_config().await;
    if models.as_ref() != &RuntimeModelConfig::from_config(config)
        || ((runtime.applied_config.subagent_optimization || config.subagent_optimization)
            && subagents.as_ref() != &RuntimeSubagentConfig::from_config(config))
    {
        return ConfigApplyStatus::Failed {
            revision,
            error: "配置已保存，但当前 Codex 实例尚未完成热更新；可重新应用配置".into(),
        };
    }
    ConfigApplyStatus::Applied { revision }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn settled(state: &AppState) -> Value {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let value = status(state);
                if value["state"] != "pending" {
                    return value;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("background configuration application should settle")
    }

    #[tokio::test]
    async fn saves_and_status_polling_do_not_wait_for_the_lifecycle_lock() {
        let directory = tempfile::tempdir().unwrap();
        let state = Arc::new(AppState::with_store(ConfigStore::new(
            directory.path().join("config.json"),
        )));
        let initial = state.config.read().await.clone();
        *state.codex_app_version_cache.lock().await = Some(runtime::CodexAppVersionCache::primed(
            initial.codex_app_path.clone(),
        ));
        let lifecycle = state.runtime_operation.lock().await;
        let saved =
            tokio::time::timeout(Duration::from_secs(3), save_codey_config(&state, initial))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(saved["configApply"]["state"], "pending");
        assert_eq!(saved["modelHotReloaded"], false);
        let mut newer = state.config.read().await.clone();
        newer.user_scripts = vec!["// 新设置".into()];
        let latest = tokio::time::timeout(Duration::from_secs(3), save_codey_config(&state, newer))
            .await
            .unwrap()
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(3), runtime_status(&state))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(snapshot["configApply"], latest["configApply"]);
        assert!(
            latest["configApply"]["revision"].as_u64().unwrap()
                > saved["configApply"]["revision"].as_u64().unwrap()
        );
        assert_eq!(state.store.load().unwrap().user_scripts, ["// 新设置"]);
        drop(lifecycle);
        assert_eq!(
            settled(&state).await["revision"],
            latest["configApply"]["revision"]
        );
    }

    #[tokio::test]
    async fn unavailable_worker_reports_failure_and_shutdown_reports_saved() {
        let unavailable = Arc::new(AppState {
            runtime_handle: None,
            ..AppState::default()
        });
        assert_eq!(enqueue(&unavailable, false)["state"], "failed");
        assert!(
            status(&unavailable)["error"]
                .as_str()
                .unwrap()
                .contains("已保存")
        );
        let state = Arc::new(AppState::default());
        state.shutting_down.store(true, Ordering::Release);
        enqueue(&state, true);
        assert_eq!(settled(&state).await["state"], "saved");
    }

    #[tokio::test]
    async fn queued_apply_waits_for_restart_without_holding_the_lifecycle_lock() {
        let state = Arc::new(AppState::default());
        state.restart_in_progress.store(true, Ordering::Release);
        let restart_guard = RestartInProgressGuard {
            state: state.clone(),
        };
        let pending = enqueue(&state, false);
        tokio::task::yield_now().await;
        let lifecycle =
            tokio::time::timeout(Duration::from_secs(1), state.runtime_operation.lock())
                .await
                .expect("scheduled restart must still be able to acquire the lifecycle lock");
        assert_eq!(status(&state), pending);
        drop(lifecycle);
        drop(restart_guard);
        assert_eq!(settled(&state).await["state"], "saved");
    }

    #[tokio::test]
    async fn successful_launch_confirms_only_the_same_config_without_pending_work() {
        let state = Arc::new(AppState::default());
        let config = state.config.read().await.clone();
        for terminal in [
            ConfigApplyStatus::Failed {
                revision: 7,
                error: "previous failure".into(),
            },
            ConfigApplyStatus::RestartRequired { revision: 7 },
            ConfigApplyStatus::Saved { revision: 7 },
        ] {
            {
                let mut queue = state.config_apply.lock().unwrap();
                queue.revision = 7;
                queue.status = terminal;
            }
            confirm_launch(&state, &config).await;
            assert_eq!(status(&state), json!({"revision":8,"state":"applied"}));
            confirm_launch(&state, &config).await;
            assert_eq!(status(&state), json!({"revision":8,"state":"applied"}));
        }
        let lifecycle = state.runtime_operation.lock().await;
        let pending = enqueue(&state, false);
        confirm_launch(&state, &config).await;
        assert_eq!(status(&state), pending);
        drop(lifecycle);
        settled(&state).await;
        state.config.write().await.user_scripts = vec!["// newer save".into()];
        let previous = status(&state);
        confirm_launch(&state, &config).await;
        assert_eq!(status(&state), previous);
    }
}
