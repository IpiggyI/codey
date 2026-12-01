use super::*;

const TEST_WATCHDOG: Duration = Duration::from_secs(15);

#[tokio::test]
async fn subagent_restart_requires_a_confirmed_registration_change() {
    for registration_changed in [false, true] {
        let initial = CodeyConfig {
            subagent_optimization: true,
            ..Default::default()
        };
        let mut latest = initial.clone();
        latest.subagent_reasoning_effort = "high".into();
        let role = latest.subagent_roles.get_mut("codey_explorer").unwrap();
        role.enabled = !role.enabled;
        let runtime = Arc::new(CodeyRuntime::for_model_delivery_test(
            initial.clone(),
            "ws://unused",
        ));
        let state = Arc::new(AppState {
            config: RwLock::new(latest.clone()),
            runtime: Mutex::new(Some(runtime.clone())),
            slow_apply_test: TestHooks {
                subagents: Some(Arc::new(move |_| {
                    if registration_changed {
                        return Err(crate::codex_config::SubagentRoleRegistrationChanged.into());
                    }
                    anyhow::bail!("test role file write failed")
                })),
            },
            ..AppState::default()
        });
        assert!(!runtime_config_requires_restart(&state, &latest).await);
        let outcome = hot_reload_runtime_subagent_config(&state, &latest).await;
        assert_eq!(outcome.requires_restart(), registration_changed);
        assert_eq!(
            outcome.health(),
            if registration_changed {
                "pending_restart"
            } else {
                "failed"
            }
        );
        assert_eq!(
            runtime_config_requires_restart(&state, &latest).await,
            registration_changed
        );
        assert_eq!(
            runtime_status(&state).await.unwrap()["restartRequired"],
            registration_changed
        );
        *state.config.write().await = initial.clone();
        assert!(!runtime_config_requires_restart(&state, &initial).await);
        runtime.mark_subagent_config_applied(&latest).await;
        assert!(!runtime_config_requires_restart(&state, &latest).await);
    }
}

#[tokio::test]
async fn unchanged_subagent_reconciliation_clears_an_earlier_restart_marker() {
    let config = CodeyConfig {
        subagent_optimization: true,
        ..Default::default()
    };
    let runtime = Arc::new(CodeyRuntime::for_model_delivery_test(
        config.clone(),
        "ws://unused",
    ));
    runtime.mark_subagent_config_requires_restart(&config).await;
    let state = Arc::new(AppState {
        config: RwLock::new(config.clone()),
        runtime: Mutex::new(Some(runtime.clone())),
        slow_apply_test: TestHooks {
            subagents: Some(Arc::new(|_| Ok(Default::default()))),
        },
        ..AppState::default()
    });
    assert!(runtime_config_requires_restart(&state, &config).await);
    assert_eq!(
        hot_reload_runtime_subagent_config(&state, &config)
            .await
            .health(),
        "healthy"
    );
    assert!(!runtime_config_requires_restart(&state, &config).await);
}

type Reconcile = dyn Fn(&CodeyConfig) -> anyhow::Result<crate::codex_config::RuntimeSubagentReconcileReport>
    + Send
    + Sync;

#[derive(Default)]
pub(super) struct TestHooks {
    pub subagents: Option<Arc<Reconcile>>,
}

async fn settled(state: &AppState) -> Value {
    tokio::time::timeout(TEST_WATCHDOG, async {
        loop {
            let result = config_apply::status(state);
            if result["state"] != "pending" {
                return result;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn save_without_waiting(state: &Arc<AppState>, config: CodeyConfig) -> Value {
    let result = tokio::time::timeout(TEST_WATCHDOG, save_codey_config(state, config))
        .await
        .expect("slow application must not block a subsequent save")
        .unwrap();
    assert_eq!(state.store.load().unwrap(), *state.config.read().await);
    result
}

#[tokio::test]
async fn role_worker_wait_releases_config_lock_and_does_not_mark_old_roles_applied() {
    let directory = tempfile::tempdir().unwrap();
    let config = CodeyConfig {
        subagent_optimization: true,
        local_router_enabled: false,
        ..Default::default()
    };
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = BlockingMutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let release_rx = BlockingMutex::new(release_rx);
    let runtime = Arc::new(CodeyRuntime::for_model_delivery_test(
        config.clone(),
        "ws://unused",
    ));
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(config.clone()),
        runtime: Mutex::new(Some(runtime.clone())),
        slow_apply_test: TestHooks {
            subagents: Some(Arc::new(move |_| {
                if let Some(entered) = entered_tx.lock().unwrap().take() {
                    entered.send(()).unwrap();
                    release_rx.lock().unwrap().recv().unwrap();
                }
                Ok(Default::default())
            })),
        },
        ..Default::default()
    });
    let delivery = tokio::spawn({
        let state = state.clone();
        async move { hot_reload_runtime_subagent_config(&state, &config).await }
    });
    entered_rx.await.unwrap();
    let mut newer = state.config.read().await.clone();
    let role = newer.subagent_roles.get_mut("codey_explorer").unwrap();
    role.reasoning_effort = if role.reasoning_effort == "high" {
        "low"
    } else {
        "high"
    }
    .into();
    save_without_waiting(&state, newer).await;
    *state.runtime.lock().await = None;
    release_tx.send(()).unwrap();
    assert_eq!(delivery.await.unwrap().health(), "superseded");
    let result = settled(&state).await;
    assert_ne!(result["state"], "failed", "{result}");
    assert_ne!(
        runtime.applied_subagent_config().await.as_ref(),
        &RuntimeSubagentConfig::from_config(&*state.config.read().await)
    );
}

#[test]
fn background_config_apply_never_calls_user_config_repair() {
    let source = include_str!("config_apply.rs");
    assert!(!source.contains("repair_codex_config("));
    assert!(!source.contains("config.toml"));
    assert!(!source.contains("patch_config("));
}

#[tokio::test]
async fn background_apply_writes_subagent_artifacts_without_touching_user_files() {
    fn snapshot(root: &std::path::Path) -> BTreeMap<PathBuf, Vec<u8>> {
        fn visit(
            root: &std::path::Path,
            dir: &std::path::Path,
            files: &mut BTreeMap<PathBuf, Vec<u8>>,
        ) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(path).unwrap(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        visit(root, root, &mut files);
        files
    }
    let directory = tempfile::tempdir().unwrap();
    let home = directory.path().join("codex-home");
    let owned = directory.path().join("codey-state");
    std::fs::create_dir_all(&home).unwrap();
    let original = b"# user-owned\nmodel = 'user-model'\n";
    std::fs::write(home.join("config.toml"), original).unwrap();
    std::fs::write(home.join("unrelated.txt"), b"unchanged").unwrap();
    let config = CodeyConfig {
        subagent_optimization: true,
        ..Default::default()
    }
    .normalize();
    let marker = owned.join("codex-lease.json");
    crate::codex_config::prepare_subagent_apply_test(&home, &marker, &config).unwrap();
    let before = snapshot(directory.path());
    let mut applied = config.clone();
    // 阻止测试连接页面；子代理文件应用仍经过完整后台队列。
    applied
        .supports_1m_context_by_provider
        .insert("test".into(), vec!["test-model".into()]);
    let runtime = Arc::new(CodeyRuntime::for_model_delivery_test(
        applied,
        "ws://unused",
    ));
    let writes = Arc::new(AtomicBool::new(false));
    let observed = writes.clone();
    let state = Arc::new(AppState {
        store: ConfigStore::new(owned.join("config.json")),
        config: RwLock::new(config.clone()),
        runtime: Mutex::new(Some(runtime)),
        slow_apply_test: TestHooks {
            subagents: Some(Arc::new(move |config| {
                let report = crate::codex_config::reconcile_subagent_apply_test(config, &marker)?;
                observed.store(report.repaired, Ordering::Release);
                Ok(report)
            })),
        },
        ..Default::default()
    });
    let mut next = config;
    let role = next.subagent_roles.get_mut("codey_explorer").unwrap();
    role.reasoning_effort = if role.reasoning_effort == "high" {
        "low"
    } else {
        "high"
    }
    .into();
    save_without_waiting(&state, next).await;
    let status = settled(&state).await;
    assert_ne!(status["state"], "failed", "{status}");
    assert!(writes.load(Ordering::Acquire));
    assert_eq!(std::fs::read(home.join("config.toml")).unwrap(), original);
    let after = snapshot(directory.path());
    let changed = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect::<std::collections::BTreeSet<_>>();
    assert!(
        changed.iter().all(|path| path.starts_with("codey-state")
            || path.starts_with("codex-home/codey-subagent-gate-v3")),
        "{changed:?}"
    );
    assert!(
        changed
            .iter()
            .any(|path| path.starts_with("codey-state/codex-constraints/runtime/agents")),
        "{changed:?}"
    );
}
