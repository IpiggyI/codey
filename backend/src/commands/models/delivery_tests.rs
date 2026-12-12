use super::*;
use crate::launcher::CodeyRuntime;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn background_model_delivery_only_waits_for_application_not_restart() {
    use crate::commands::{config_apply, runtime_config_requires_restart, runtime_status};
    for delivered in ["active", "deferred"] {
        let mut renderer = Renderer::start().await;
        let initial = config_with_models(&["old"]);
        let latest = config_with_models(&["new"]);
        let state = state_with_runtime(&initial, &renderer).await;
        let lifecycle = state.runtime_operation.lock().await;
        *state.config.write().await = latest.clone();
        config_apply::enqueue(&state, false);
        assert!(!runtime_config_requires_restart(&state, &latest).await);
        assert_eq!(
            runtime_status(&state).await.unwrap()["restartRequired"],
            false
        );
        drop(lifecycle);
        let attempt = renderer.next().await;
        assert_models(&attempt.catalog, &["new"]);
        attempt
            .reply
            .send(json!({"ok":true,"delivered":delivered}))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while config_apply::status(&state)["state"] == "pending" {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(config_apply::status(&state)["state"], "applied");
        assert!(!runtime_config_requires_restart(&state, &latest).await);
        assert_eq!(
            runtime_status(&state).await.unwrap()["restartRequired"],
            false
        );
    }
}

#[tokio::test]
async fn background_subagent_changes_apply_without_explicit_reconciliation() {
    use crate::commands::{config_apply, slow_apply_tests::TestHooks};
    let mut renderer = Renderer::start().await;
    let mut initial = config_with_models(&["old"]);
    initial.subagent_optimization = true;
    let mut latest = initial.clone();
    latest.subagent_reasoning_effort = "high".into();
    let runtime = Arc::new(CodeyRuntime::for_model_delivery_test(
        initial,
        &renderer.url,
    ));
    let state = Arc::new(AppState {
        config: tokio::sync::RwLock::new(latest.clone()),
        runtime: tokio::sync::Mutex::new(Some(runtime.clone())),
        slow_apply_test: TestHooks {
            subagents: Some(Arc::new(|_| Ok(Default::default()))),
        },
        ..AppState::default()
    });
    config_apply::enqueue(&state, false);
    renderer
        .next()
        .await
        .reply
        .send(json!({"ok":true,"delivered":"active"}))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while config_apply::status(&state)["state"] == "pending" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(config_apply::status(&state)["state"], "applied");
    assert_eq!(
        runtime.applied_subagent_config().await.as_ref(),
        &crate::launcher::RuntimeSubagentConfig::from_config(&latest)
    );
}

struct DeliveryAttempt {
    catalog: Value,
    reply: oneshot::Sender<Value>,
}

struct Renderer {
    url: String,
    attempts: mpsc::UnboundedReceiver<DeliveryAttempt>,
    task: tokio::task::JoinHandle<()>,
}

impl Renderer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (sender, attempts) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                let request: Value =
                    serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap())
                        .unwrap();
                assert_eq!(request["method"], "Runtime.evaluate");
                let expression = request["params"]["expression"].as_str().unwrap();
                let catalog = expression
                    .split_once("const expectedCatalog = ")
                    .unwrap()
                    .1
                    .split_once(";\n")
                    .unwrap()
                    .0;
                let (reply, receiver) = oneshot::channel();
                sender
                    .send(DeliveryAttempt {
                        catalog: serde_json::from_str(catalog).unwrap(),
                        reply,
                    })
                    .unwrap();
                let report = receiver.await.unwrap();
                socket
                    .send(Message::Text(
                        json!({
                            "id": request["id"],
                            "result": {"result": {"type": "string", "value": report.to_string()}},
                        })
                        .to_string()
                        .into(),
                    ))
                    .await
                    .unwrap();
            }
        });
        Self {
            url,
            attempts,
            task,
        }
    }

    async fn next(&mut self) -> DeliveryAttempt {
        tokio::time::timeout(Duration::from_secs(5), self.attempts.recv())
            .await
            .expect("模型目录应在限定时间内送达")
            .unwrap()
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn config_with_models(models: &[&str]) -> CodeyConfig {
    let mut profile = ProviderProfile::new("Relay");
    profile.id = "delivery-test".into();
    profile.base_url = "https://relay.example/v1".into();
    profile.api_key = "test-key".into();
    profile.normalize();
    CodeyConfig {
        local_router_enabled: true,
        active_profile_id: profile.id.clone(),
        selected_models_by_provider: BTreeMap::from([(
            profile.provider_id().to_string(),
            models.iter().map(|model| (*model).to_string()).collect(),
        )]),
        profiles: vec![profile],
        ..CodeyConfig::default()
    }
    .normalize()
}

fn assert_models(catalog: &Value, models: &[&str]) {
    assert_eq!(
        catalog["models"],
        json!(
            models
                .iter()
                .map(|model| format!("delivery-test/{model}"))
                .collect::<Vec<_>>()
        )
    );
}

async fn state_with_runtime(config: &CodeyConfig, renderer: &Renderer) -> Arc<AppState> {
    Arc::new(AppState {
        config: tokio::sync::RwLock::new(config.clone()),
        runtime: tokio::sync::Mutex::new(Some(Arc::new(CodeyRuntime::for_model_delivery_test(
            config.clone(),
            &renderer.url,
        )))),
        ..AppState::default()
    })
}

#[tokio::test]
async fn queued_delivery_uses_latest_config_and_catalog_reads_wait_for_commit() {
    let mut renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = state_with_runtime(&initial, &renderer).await;
    let guard = state.model_delivery_lock.lock().await;
    let reload = hot_reload_runtime_models(&state);
    tokio::pin!(reload);
    assert!(futures_util::poll!(reload.as_mut()).is_pending());
    let latest = config_with_models(&["old", "new"]);
    *state.config.write().await = latest.clone();
    drop(guard);

    let attempt = tokio::select! {
        _ = &mut reload => panic!("热更新必须等待渲染端确认"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&attempt.catalog, &["old", "new"]);
    assert!(state.runtime_operation.try_lock().is_err());
    assert!(state.config_write_lock.try_lock().is_ok());
    assert!(state.config.try_write().is_ok());
    let catalog_read = state.bridge_request("/codex-model-catalog".into(), json!({}));
    tokio::pin!(catalog_read);
    assert!(futures_util::poll!(catalog_read.as_mut()).is_pending());

    attempt
        .reply
        .send(json!({"ok": true, "delivered": "active"}))
        .unwrap();
    assert!(reload.await.reloaded);
    assert_models(&catalog_read.await, &["old", "new"]);
    let runtime = state.runtime.lock().await.clone().unwrap();
    assert_eq!(
        (*runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&latest)
    );
}

#[tokio::test]
async fn failed_delivery_restores_both_sides_and_retry_uses_saved_models() {
    let mut renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = state_with_runtime(&initial, &renderer).await;
    let runtime = state.runtime.lock().await.clone().unwrap();
    let latest = config_with_models(&["new"]);
    *state.config.write().await = latest.clone();
    let reload = hot_reload_runtime_models(&state);
    tokio::pin!(reload);

    let attempt = tokio::select! {
        _ = &mut reload => panic!("热更新必须等待确认"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&attempt.catalog, &["new"]);
    attempt
        .reply
        .send(json!({"ok": false, "error": "cache write failed"}))
        .unwrap();
    let rollback = tokio::select! {
        _ = &mut reload => panic!("失败后必须恢复渲染端目录"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&rollback.catalog, &["old"]);
    rollback.reply.send(json!({"ok": true})).unwrap();
    let outcome = reload.await;
    assert!(!outcome.reloaded);
    assert!(outcome.error.unwrap().contains("cache write failed"));
    assert_eq!(*state.config.read().await, latest);
    assert_eq!(
        (*runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&initial)
    );
    assert_models(
        &runtime_renderer_model_catalog(&state).await.unwrap(),
        &["old"],
    );

    let retry = hot_reload_runtime_models(&state);
    tokio::pin!(retry);
    let attempt = tokio::select! {
        _ = &mut retry => panic!("重试应重新送达"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&attempt.catalog, &["new"]);
    attempt
        .reply
        .send(json!({"ok": true, "delivered": "deferred"}))
        .unwrap();
    let outcome = retry.await;
    assert!(outcome.reloaded && outcome.deferred);
    assert_eq!(
        (*runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&latest)
    );
}

#[tokio::test]
async fn reload_waits_for_runtime_replacement_without_holding_config_locks() {
    let mut renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = state_with_runtime(&initial, &renderer).await;
    let old_runtime = state.runtime.lock().await.clone().unwrap();
    let lifecycle = state.runtime_operation.lock().await;
    let reload = hot_reload_runtime_models(&state);
    tokio::pin!(reload);
    assert!(futures_util::poll!(reload.as_mut()).is_pending());
    assert!(state.model_delivery_lock.try_lock().is_ok());
    assert!(state.config_write_lock.try_lock().is_ok());
    let latest = config_with_models(&["new"]);
    *state.config.write().await = latest.clone();
    let replacement = Arc::new(CodeyRuntime::for_model_delivery_test(
        latest.clone(),
        &renderer.url,
    ));
    *state.runtime.lock().await = Some(Arc::clone(&replacement));
    drop(lifecycle);

    let attempt = tokio::select! {
        _ = &mut reload => panic!("应更新替换后的运行时"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&attempt.catalog, &["new"]);
    attempt.reply.send(json!({"ok": true})).unwrap();
    assert!(reload.await.reloaded);
    assert_eq!(
        (*old_runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&initial)
    );
    assert_eq!(
        (*replacement.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&latest)
    );
}

#[tokio::test]
async fn router_mode_change_does_not_publish_an_unapplied_catalog() {
    let renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = state_with_runtime(&initial, &renderer).await;
    state.config.write().await.local_router_enabled = false;
    assert!(!hot_reload_runtime_models(&state).await.reloaded);
    assert_models(
        &runtime_renderer_model_catalog(&state).await.unwrap(),
        &["old"],
    );
}

#[tokio::test]
async fn renderer_replacement_retries_even_after_success_or_with_the_same_url() {
    for (old_success, same_url) in [(true, false), (false, false), (true, true), (false, true)] {
        let mut original = Renderer::start().await;
        let mut replacement = Renderer::start().await;
        let initial = config_with_models(&["old"]);
        let latest = config_with_models(&["new"]);
        let state = state_with_runtime(&initial, &original).await;
        let runtime = state.runtime.lock().await.clone().unwrap();
        *state.config.write().await = latest.clone();
        let reload = hot_reload_runtime_models(&state);
        tokio::pin!(reload);
        let attempt = tokio::select! {
            _ = &mut reload => panic!("热更新必须等待旧页面响应"),
            attempt = original.next() => attempt,
        };
        let current = if same_url {
            &mut original
        } else {
            &mut replacement
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            runtime.replace_model_delivery_target_for_test(&current.url),
        )
        .await
        .expect("CDP 等待期间不能阻止页面目标切换");
        attempt
            .reply
            .send(json!({"ok": old_success, "error": "old renderer", "delivered": "active"}))
            .unwrap();
        let retry = tokio::select! {
            _ = &mut reload => panic!("目标切换后必须向当前页面重新推送"),
            attempt = current.next() => attempt,
        };
        assert_models(&retry.catalog, &["new"]);
        assert_eq!(
            (*runtime.applied_model_config().await),
            crate::launcher::RuntimeModelConfig::from_config(&initial)
        );
        retry
            .reply
            .send(json!({"ok": true, "delivered": "deferred"}))
            .unwrap();
        let outcome = reload.await;
        assert!(outcome.reloaded && outcome.deferred);
        assert!(outcome.error.is_none());
        assert_eq!(
            (*runtime.applied_model_config().await),
            crate::launcher::RuntimeModelConfig::from_config(&latest)
        );
    }
}

#[tokio::test]
async fn repeated_renderer_replacement_is_bounded_and_reports_rollback_failure() {
    let mut original = Renderer::start().await;
    let mut replacement = Renderer::start().await;
    let mut current = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let latest = config_with_models(&["new"]);
    let state = state_with_runtime(&initial, &original).await;
    let runtime = state.runtime.lock().await.clone().unwrap();
    *state.config.write().await = latest.clone();
    let reload = hot_reload_runtime_models(&state);
    tokio::pin!(reload);
    let attempt = tokio::select! {
        _ = &mut reload => panic!("应向原页面推送目录"),
        attempt = original.next() => attempt,
    };
    runtime
        .replace_model_delivery_target_for_test(&replacement.url)
        .await;
    attempt.reply.send(json!({"ok": true})).unwrap();
    let retry = tokio::select! {
        _ = &mut reload => panic!("应向替换后的页面重试"),
        attempt = replacement.next() => attempt,
    };
    assert_models(&retry.catalog, &["new"]);
    runtime
        .replace_model_delivery_target_for_test(&current.url)
        .await;
    retry.reply.send(json!({"ok": true})).unwrap();
    let rollback = tokio::select! {
        _ = &mut reload => panic!("连续目标切换后应恢复原目录"),
        attempt = current.next() => attempt,
    };
    assert_models(&rollback.catalog, &["old"]);
    rollback
        .reply
        .send(json!({"ok": false, "error": "rollback rejected"}))
        .unwrap();
    let outcome = reload.await;
    assert!(!outcome.reloaded);
    let error = outcome.error.unwrap();
    assert!(error.contains("页面连续重连"));
    assert!(error.contains("恢复原模型列表失败"));
    assert!(error.contains("rollback rejected"));
    assert_eq!(
        (*runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&initial)
    );
    assert_eq!(*state.config.read().await, latest);
}

#[tokio::test]
async fn rollback_follows_renderer_replacement() {
    let mut original = Renderer::start().await;
    let mut replacement = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = state_with_runtime(&initial, &original).await;
    let runtime = state.runtime.lock().await.clone().unwrap();
    *state.config.write().await = config_with_models(&["new"]);
    let reload = hot_reload_runtime_models(&state);
    tokio::pin!(reload);
    let attempt = tokio::select! {
        _ = &mut reload => panic!("应推送新目录"),
        attempt = original.next() => attempt,
    };
    attempt
        .reply
        .send(json!({"ok": false, "error": "delivery rejected"}))
        .unwrap();
    let rollback = tokio::select! {
        _ = &mut reload => panic!("应恢复原目录"),
        attempt = original.next() => attempt,
    };
    assert_models(&rollback.catalog, &["old"]);
    runtime
        .replace_model_delivery_target_for_test(&replacement.url)
        .await;
    rollback
        .reply
        .send(json!({"ok": false, "error": "old renderer closed"}))
        .unwrap();
    let retry = tokio::select! {
        _ = &mut reload => panic!("恢复目录也应使用当前页面目标"),
        attempt = replacement.next() => attempt,
    };
    assert_models(&retry.catalog, &["old"]);
    retry.reply.send(json!({"ok": true})).unwrap();
    let outcome = reload.await;
    assert!(!outcome.reloaded);
    let error = outcome.error.unwrap();
    assert!(error.contains("delivery rejected"));
    assert!(!error.contains("恢复原模型列表失败"));
    assert_eq!(
        (*runtime.applied_model_config().await),
        crate::launcher::RuntimeModelConfig::from_config(&initial)
    );
}

#[tokio::test]
async fn apply_model_delivery_uses_its_captured_config() {
    let mut renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let snapshot = config_with_models(&["captured"]);
    let state = state_with_runtime(&initial, &renderer).await;
    *state.config.write().await = config_with_models(&["saved-later"]);
    let delivery = hot_reload_runtime_models_locked(&state, Some(&snapshot));
    tokio::pin!(delivery);
    let attempt = tokio::select! {
        _ = &mut delivery => panic!("未投递已取出的配置快照"),
        attempt = renderer.next() => attempt,
    };
    assert_models(&attempt.catalog, &["captured"]);
    attempt.reply.send(json!({"ok":true})).unwrap();
    assert!(delivery.await.reloaded);
}

#[tokio::test]
async fn reverting_an_in_flight_apply_reconciles_roles_and_publishes_the_latest_revision() {
    use crate::commands::{config_apply, slow_apply_tests::TestHooks};
    let mut renderer = Renderer::start().await;
    let mut initial = config_with_models(&["old"]);
    initial.subagent_optimization = true;
    let mut changed = initial.clone();
    changed
        .subagent_roles
        .get_mut("codey_explorer")
        .unwrap()
        .reasoning_effort = "high".into();
    let (entered_tx, entered_rx) = oneshot::channel();
    let entered_tx = std::sync::Mutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = std::sync::Mutex::new(release_rx);
    let role_on_disk = Arc::new(std::sync::Mutex::new(String::new()));
    let written_role = role_on_disk.clone();
    let state = Arc::new(AppState {
        config: tokio::sync::RwLock::new(changed),
        runtime: tokio::sync::Mutex::new(Some(Arc::new(CodeyRuntime::for_model_delivery_test(
            initial.clone(),
            &renderer.url,
        )))),
        slow_apply_test: TestHooks {
            subagents: Some(Arc::new(move |config| {
                *written_role.lock().unwrap() = config.subagent_roles["codey_explorer"]
                    .reasoning_effort
                    .clone();
                if let Some(entered) = entered_tx.lock().unwrap().take() {
                    entered.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
                Ok(Default::default())
            })),
        },
        ..AppState::default()
    });
    let older = config_apply::enqueue(&state, false);
    renderer
        .next()
        .await
        .reply
        .send(json!({"ok":true}))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), entered_rx)
        .await
        .unwrap()
        .unwrap();
    let latest = {
        let _commit = state.config_write_lock.lock().await;
        *state.config.write().await = initial.clone();
        config_apply::enqueue(&state, false)
    };
    assert_ne!(older["revision"], latest["revision"]);
    release_tx.send(()).unwrap();
    let final_delivery = renderer.next().await;
    assert_eq!(config_apply::status(&state), latest);
    final_delivery.reply.send(json!({"ok":true})).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while config_apply::status(&state)["state"] == "pending" {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        config_apply::status(&state),
        json!({"state":"applied","revision":latest["revision"]})
    );
    assert_eq!(
        *role_on_disk.lock().unwrap(),
        initial.subagent_roles["codey_explorer"].reasoning_effort
    );
}

#[tokio::test]
async fn config_apply_confirmation_cannot_overtake_a_channel_switch() {
    use crate::commands::{channels::change_channel_at, config_apply};
    let (home, _) = crate::channels::tests::fixture();
    let mut renderer = Renderer::start().await;
    let mut initial = config_with_models(&["old"]);
    initial.attach_current_provider_snapshot(
        crate::codex_provider::current_provider_snapshot_for_config(home.path(), &initial).unwrap(),
    );
    let mut pending = config_with_models(&["new"]);
    pending
        .current_provider_snapshot
        .clone_from(&initial.current_provider_snapshot);
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(home.path().join("codey/config.json")),
        config: tokio::sync::RwLock::new(pending),
        runtime: tokio::sync::Mutex::new(Some(Arc::new(CodeyRuntime::for_model_delivery_test(
            initial,
            &renderer.url,
        )))),
        ..AppState::default()
    });
    let previous = config_apply::enqueue(&state, false);
    let confirmation = renderer.next().await;
    let switched = change_channel_at(
        &state,
        &json!({"channelId":"provider:b.dot","expectedRevision":0}),
        false,
        home.path(),
    )
    .await
    .unwrap();
    assert_eq!(switched["restartRequired"], true);
    confirmation.reply.send(json!({"ok":true})).unwrap();
    let status = settle_config_apply_with_renderer(&state, &mut renderer).await;
    assert_eq!(status["state"], "restart_required", "{status}");
    assert!(status["revision"].as_u64().unwrap() > previous["revision"].as_u64().unwrap());
}

#[tokio::test]
async fn config_apply_rechecks_configuration_saved_outside_its_queue() {
    use crate::commands::config_apply;
    let directory = tempfile::tempdir().unwrap();
    let mut renderer = Renderer::start().await;
    let initial = config_with_models(&["old"]);
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(directory.path().join("config.json")),
        config: tokio::sync::RwLock::new(config_with_models(&["new"])),
        runtime: tokio::sync::Mutex::new(Some(Arc::new(CodeyRuntime::for_model_delivery_test(
            initial,
            &renderer.url,
        )))),
        ..AppState::default()
    });
    let previous = config_apply::enqueue(&state, false);
    let confirmation = renderer.next().await;
    {
        let _commit = state.config_write_lock.lock().await;
        let mut config = state.config.write().await;
        config.user_scripts.push("// requires restart".into());
        config.settings_revision += 1;
        state.store.save(&config).unwrap();
    }
    confirmation.reply.send(json!({"ok":true})).unwrap();
    let status = settle_config_apply_with_renderer(&state, &mut renderer).await;
    assert_eq!(status["state"], "restart_required", "{status}");
    assert!(status["revision"].as_u64().unwrap() > previous["revision"].as_u64().unwrap());
}

async fn settle_config_apply_with_renderer(state: &AppState, renderer: &mut Renderer) -> Value {
    use crate::commands::config_apply;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = config_apply::status(state);
            if status["state"] != "pending" {
                break status;
            }
            tokio::select! {
                attempt = renderer.next() => attempt.reply.send(json!({"ok":true})).unwrap(),
                _ = tokio::task::yield_now() => {}
            }
        }
    })
    .await
    .unwrap()
}
