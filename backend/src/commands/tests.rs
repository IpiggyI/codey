use super::*;
use crate::config::ProviderProfile;

#[tokio::test]
async fn session_provider_bridge_rejects_invalid_requests_and_concurrent_restart() {
    let home = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState::with_store(ConfigStore::new(
        home.path().join("config.json"),
    )));
    let payload =
        json!({"sessionId":"../invalid", "expectedSourceProvider":"a", "targetProvider":"b"});
    for path in ["/session/provider/inspect", "/session/provider/migrate"] {
        let result = state.bridge_request(path.into(), payload.clone()).await;
        assert_eq!(result["status"], "failed");
        assert_eq!(result["message"], "会话 ID 无效");
        assert!(!state.restart_in_progress.load(Ordering::Acquire));
        assert!(state.restart_task.lock().await.is_none());
    }
    state.restart_in_progress.store(true, Ordering::Release);
    let result = state
        .bridge_request("/session/provider/migrate".into(), payload)
        .await;
    assert_eq!(result, json!({"status":"already_restarting"}));
    assert!(state.restart_task.lock().await.is_none());
}

#[tokio::test]
async fn shared_http_client_is_lazy_and_reused_by_concurrent_callers() {
    let directory = tempfile::tempdir().unwrap();
    let state = AppState::with_store(ConfigStore::new(directory.path().join("config.json")));
    assert!(state.http_client.get().is_none());

    let (first, second) = tokio::join!(state.http_client(), state.http_client());
    let first = first.unwrap();
    assert!(std::ptr::eq(first, second.unwrap()));
    assert!(std::ptr::eq(first, state.http_client().await.unwrap()));
}

#[tokio::test]
async fn official_account_export_rejects_a_missing_account() {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        ..AppState::default()
    });
    let id = "0".repeat(64);
    let result = official_accounts::invoke(
        &state,
        "export_official_account_credential",
        &json!({"accountId":id}),
        directory.path(),
    )
    .await;
    assert_eq!(result.unwrap_err(), format!("找不到要导出的官方账号：{id}"));
    let result = invoke_api(&state, "export_official_account_credential", json!({})).await;
    assert_eq!(result["status"], "failed");
    assert!(result["message"].as_str().unwrap().contains("accountId"));
}

#[tokio::test]
async fn official_account_export_returns_only_the_requested_credential_and_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        ..AppState::default()
    });
    let mut record = crate::official_accounts::Account::from_auth(json!({
        "auth_mode":"chatgpt", "tokens":{"account_id":"acct_export","access_token":"test-access",
        "refresh_token":"test-refresh"},"last_refresh":"2026-01-01T00:00:00Z"
    }))
    .unwrap();
    record.email = Some("export@example.com".into());
    record.plan_type = Some("pro".into());
    let record = state.official_accounts().upsert(record).unwrap();
    let mut other_auth = record.auth.clone();
    other_auth["tokens"]["account_id"] = json!("other-account");
    other_auth["tokens"]["access_token"] = json!("other-access");
    let other = state
        .official_accounts()
        .upsert(crate::official_accounts::Account::from_auth(other_auth.clone()).unwrap())
        .unwrap();
    let home = directory.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let result = official_accounts::invoke(
        &state,
        "export_official_account_credential",
        &json!({"accountId":format!(" {} ",record.id)}),
        &home,
    )
    .await
    .unwrap();
    assert_eq!(result["status"], "ok");
    assert_eq!(result["fileName"], "codey-official-acct_export.json");
    let content = result["content"].as_str().unwrap();
    let credential: Value = serde_json::from_str(content).unwrap();
    assert_eq!(content, serde_json::to_string_pretty(&credential).unwrap());
    assert_eq!(
        credential,
        json!({"email":record.email,"accountId":"acct_export",
        "planType":record.plan_type,"auth":record.auth})
    );
    assert!(!content.contains("other-access"));
    assert_eq!(
        state
            .official_accounts()
            .get(&other.id)
            .unwrap()
            .unwrap()
            .auth,
        other_auth
    );
    state.official_accounts().remove(&record.id).unwrap();
    let imported = official_accounts::invoke(
        &state,
        "import_official_account_credential",
        &json!({"credential":content}),
        &home,
    )
    .await
    .unwrap();
    assert_eq!(imported["accountId"], record.id);
    let imported = state.official_accounts().get(&record.id).unwrap().unwrap();
    assert_eq!(imported.id, record.id);
    assert_eq!(imported.email, record.email);
    assert_eq!(imported.plan_type, record.plan_type);
    assert_eq!(imported.auth, record.auth);
    assert!(!home.join("auth.json").exists());
}

#[tokio::test]
async fn official_account_export_syncs_default_and_rejects_oversized_content() {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        ..AppState::default()
    });
    let auth = json!({"auth_mode":"chatgpt", "tokens":{"account_id":"default","access_token":"old"},
        "last_refresh":"2026-01-01T00:00:00Z"});
    let record = state
        .official_accounts()
        .upsert(crate::official_accounts::Account::from_auth(auth.clone()).unwrap())
        .unwrap();
    let home = directory.path().join("codex");
    std::fs::create_dir(&home).unwrap();
    let mut fresh = auth;
    fresh["tokens"]["access_token"] = json!("refreshed");
    fresh["last_refresh"] = json!("2026-02-01T00:00:00Z");
    let bytes = serde_json::to_vec(&fresh).unwrap();
    std::fs::write(home.join("auth.json"), &bytes).unwrap();
    let args = json!({"accountId":record.id});
    let result =
        official_accounts::invoke(&state, "export_official_account_credential", &args, &home)
            .await
            .unwrap();
    let credential: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
    assert_eq!(credential["auth"], fresh);
    assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), bytes);
    fresh["tokens"]["access_token"] =
        json!("x".repeat(crate::official_accounts::MAX_MANUAL_CREDENTIAL_BYTES));
    std::fs::write(home.join("auth.json"), serde_json::to_vec(&fresh).unwrap()).unwrap();
    let error =
        official_accounts::invoke(&state, "export_official_account_credential", &args, &home)
            .await
            .unwrap_err();
    assert_eq!(
        error,
        "账号凭据超过现有手动导入的大小上限，无法生成可导入的 JSON"
    );
}

#[tokio::test]
async fn conversation_stats_bridge_returns_record_snapshot_envelope() {
    let directory = tempfile::tempdir().unwrap();
    let id = "00000000-0000-0000-0000-000000000034";
    let sessions = directory.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join(format!("rollout-2026-10-28T00-00-00-{id}.jsonl")), format!(
        "{}\n{}\n{}\n",
        json!({"type":"session_meta","payload":{"id":id}}),
        json!({"type":"event_msg","timestamp":"2026-10-28T00:00:00Z","payload":{"type":"task_started","turn_id":"one"}}),
        json!({"type":"event_msg","timestamp":"2026-10-28T00:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"total_tokens":123}}}})
    )).unwrap();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        stats_codex_home: Some(directory.path().to_owned()),
        ..AppState::default()
    });
    let result = state
        .bridge_request(
            "/session/stats".into(),
            json!({"sessionId":format!("local:{id}")}),
        )
        .await;
    assert_eq!(result["status"], "ok");
    assert_eq!(result["stats"]["totalTokens"], 123);
    assert_eq!(result["stats"]["turnCount"], 1);
    assert_eq!(result["stats"]["lastTurn"]["id"], "one");
    assert_eq!(result.as_object().unwrap().len(), 2);
    let empty = state
        .bridge_request(
            "/session/stats".into(),
            json!({"sessionId":"00000000-0000-0000-0000-000000000035"}),
        )
        .await;
    assert_eq!(empty, json!({"status":"ok","stats":null}));
    let invalid = state
        .bridge_request("/session/stats".into(), json!({}))
        .await;
    assert_eq!(invalid["status"], "failed");
}

#[tokio::test]
async fn model_save_routes_accept_missing_or_null_ids_without_weakening_required_routes() {
    let directory = tempfile::tempdir().unwrap();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(CodeyConfig {
            local_router_enabled: true,
            profiles: Vec::new(),
            active_profile_id: "missing-route".into(),
            ..CodeyConfig::default()
        }),
        ..AppState::default()
    });
    for (command, payload, omitted_route_message, null_route_message, missing_route_message) in [
        (
            "save_selected_models",
            json!({ "officialModels": [], "thirdPartyModels": ["model-a"] }),
            "当前没有可用的 provider 模型清单",
            "当前没有可用的 provider 模型清单",
            "找不到要配置模型的线路",
        ),
        (
            "save_default_model",
            json!({ "model": "model-a" }),
            "模型 model-a 当前不可用，无法设为默认",
            "参数 routeId 无效：invalid type: null, expected a string",
            "模型 model-a 当前不可用，无法设为默认",
        ),
    ] {
        for (route_id, expected_message) in [
            (None, omitted_route_message),
            (Some(Value::Null), null_route_message),
            (Some(json!("missing-route")), missing_route_message),
        ] {
            let mut args = payload.clone();
            if let Some(route_id) = route_id {
                args["routeId"] = route_id;
            }
            let result = invoke_api(&state, command, args).await;
            assert_eq!(result["status"], "failed");
            // Reaching route lookup proves the request passed argument parsing;
            // a missing fixture route prevents any configuration writes.
            assert_eq!(result["message"], expected_message, "{command}");
        }
        for route_id in [json!(7), json!(false), json!([]), json!({})] {
            let mut args = payload.clone();
            args["routeId"] = route_id;
            let result = invoke_api(&state, command, args).await;
            assert_eq!(result["status"], "failed");
            assert!(
                result["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("参数 routeId 无效")
            );
        }
    }
    let result = invoke_api(
        &state,
        "delete_route",
        json!({ "routeId": null, "expectedRevision": 0 }),
    )
    .await;
    assert_eq!(result["message"], "未知 Codey API 命令：delete_route");
}

#[tokio::test]
async fn request_log_query_api_reports_ndjson_as_not_queryable() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    config.route_request_log.backend = crate::config::RouteRequestLogBackend::Ndjson;
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(config),
        ..AppState::default()
    });

    let result = invoke_api(
        &state,
        "query_route_request_logs",
        json!({"page": 1, "pageSize": 25}),
    )
    .await;

    assert_eq!(result["status"], "unavailable");
    assert_eq!(result["backend"], "ndjson");
    assert_eq!(result["queryable"], false);
    assert_eq!(result["reason"], "ndjson_not_queryable");
}

#[tokio::test]
async fn request_log_query_api_rejects_excessive_page_sizes() {
    let state = Arc::new(AppState::default());

    let result = invoke_api(
        &state,
        "query_route_request_logs",
        json!({"page": 1, "pageSize": 101}),
    )
    .await;

    assert_eq!(result["status"], "failed");
    assert!(result["message"].as_str().unwrap().contains("每页条数"));
}

#[test]
fn bridge_field_helpers_preserve_existing_payload_semantics() {
    let payload = json!({
        "text": "  value  ",
        "offset": 42,
        "wrongText": 7,
        "wrongOffset": "42",
        "items": [" first ", "", "second", "third"],
    });

    assert_eq!(bridge_string(&payload, "text").unwrap(), "  value  ");
    assert_eq!(bridge_string(&payload, "missing").unwrap(), "");
    assert!(bridge_string(&payload, "wrongText").is_err());
    assert_eq!(argument::<u64>(&payload, "offset").unwrap(), 42);
    assert!(argument::<u64>(&payload, "missing").is_err());
    assert!(argument::<u64>(&payload, "wrongOffset").is_err());
    assert_eq!(
        bridge_string_array(&payload, "items", 2).unwrap(),
        vec!["first".to_string(), "second".to_string()]
    );
    assert!(
        bridge_string_array(&payload, "missing", 2)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn user_fastctx_prevents_enabling_the_embedded_tools() {
    let available = FastContextToolsStatus::default();
    assert!(embedded_fast_context_tools_enabled(true, &available));
    assert!(!embedded_fast_context_tools_enabled(false, &available));

    let user_configured = FastContextToolsStatus {
        user_configured: true,
        detection_failed: false,
        server_id: Some("fastctx".to_string()),
    };
    assert!(!embedded_fast_context_tools_enabled(true, &user_configured));

    let detection_failed = FastContextToolsStatus {
        user_configured: false,
        detection_failed: true,
        server_id: None,
    };
    assert!(!embedded_fast_context_tools_enabled(
        true,
        &detection_failed
    ));
    assert_eq!(
        fast_context_tools_status_or_blocked::<&str>(Err("invalid config")),
        detection_failed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_metadata_cache_operations_are_serialized_in_blocking_workers() {
    let state = Arc::new(AppState::default());
    let first_started = Arc::new(AtomicBool::new(false));
    let second_started = Arc::new(AtomicBool::new(false));
    let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let first = tokio::spawn({
        let state = Arc::clone(&state);
        let first_started = Arc::clone(&first_started);
        let release = Arc::clone(&release);
        async move {
            with_session_metadata_cache(&state, "first cache operation", move |_| {
                first_started.store(true, Ordering::Release);
                let (released, signal) = &*release;
                let guard = released
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let guard = signal
                    .wait_while(guard, |released| !*released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                drop(guard);
                1
            })
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while !first_started.load(Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first cache operation should start");

    let second_contended = state.session_metadata_cache_contended.notified();
    let second = tokio::spawn({
        let state = Arc::clone(&state);
        let second_started = Arc::clone(&second_started);
        async move {
            with_session_metadata_cache(&state, "second cache operation", move |_| {
                second_started.store(true, Ordering::Release);
                2
            })
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(1), second_contended)
        .await
        .expect("the second cache operation did not contend for exclusive ownership");
    assert!(
        !second_started.load(Ordering::Acquire),
        "the second operation must wait for exclusive cache ownership"
    );

    let (released, signal) = &*release;
    *released
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
    signal.notify_all();

    assert_eq!(first.await.unwrap().unwrap(), 1);
    assert_eq!(second.await.unwrap().unwrap(), 2);
    assert!(second_started.load(Ordering::Acquire));
}

#[test]
fn renderer_settings_keep_editable_credentials_and_clear_notification_secrets() {
    let mut config = CodeyConfig::default();
    config.prompt_optimization.api_key = "optimizer-secret".to_string();
    config.hide_full_access_warning = true;
    config.webhook.url = "https://open.feishu.cn/legacy-secret".to_string();
    config.webhook.channels.push(NotificationChannelConfig {
        id: "feishu-1".to_string(),
        url: "https://open.feishu.cn/open-apis/bot/v2/hook/feishu-secret".to_string(),
        ..NotificationChannelConfig::default()
    });
    config.webhook.channels.push(NotificationChannelConfig {
        id: "telegram-1".to_string(),
        kind: crate::notifications::NotificationChannelKind::Telegram,
        bot_token: "telegram-secret".to_string(),
        chat_id: "-100123".to_string(),
        ..NotificationChannelConfig::default()
    });
    config.webhook.channels.push(NotificationChannelConfig {
        id: "wecom-1".to_string(),
        kind: crate::notifications::NotificationChannelKind::Wecom,
        url: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=wecom-secret".to_string(),
        ..NotificationChannelConfig::default()
    });
    config.webhook.channels.push(NotificationChannelConfig {
        id: "wechat-claw-1".to_string(),
        kind: crate::notifications::NotificationChannelKind::WechatClaw,
        url: "https://ilinkai.weixin.qq.com".to_string(),
        bot_token: "wechat-claw-secret".to_string(),
        context_token: "wechat-context-secret".to_string(),
        chat_id: "user@im.wechat".to_string(),
        ..NotificationChannelConfig::default()
    });

    config.webhook.channels.push(NotificationChannelConfig {
        id: "ntfy-1".to_string(),
        kind: crate::notifications::NotificationChannelKind::Ntfy,
        url: "https://ntfy.example.com".to_string(),
        bot_token: "ntfy-access-secret".to_string(),
        chat_id: "codey-topic".to_string(),
        ..NotificationChannelConfig::default()
    });

    let public = serde_json::to_value(redacted_config(&config)).unwrap();

    assert_eq!(public["promptOptimization"]["apiKey"], "");
    assert_eq!(public["promptOptimization"]["apiKeyConfigured"], true);
    assert_eq!(public["hideFullAccessWarning"], true);
    assert!(public["webhook"].get("url").is_none());
    assert_eq!(public["webhook"]["channels"][0]["url"], "");
    assert_eq!(public["webhook"]["channels"][0]["urlConfigured"], true);
    assert_eq!(public["webhook"]["channels"][1]["botToken"], "");
    assert_eq!(public["webhook"]["channels"][1]["botTokenConfigured"], true);
    assert_eq!(public["webhook"]["channels"][2]["url"], "");
    assert_eq!(public["webhook"]["channels"][2]["urlConfigured"], true);
    assert_eq!(public["webhook"]["channels"][3]["botToken"], "");
    assert_eq!(public["webhook"]["channels"][3]["botTokenConfigured"], true);
    assert_eq!(public["webhook"]["channels"][3]["contextToken"], "");
    assert_eq!(
        public["webhook"]["channels"][3]["contextTokenConfigured"],
        true
    );
    assert_eq!(
        public["webhook"]["channels"][4]["url"],
        "https://ntfy.example.com"
    );
    assert_eq!(public["webhook"]["channels"][4]["urlConfigured"], true);
    assert_eq!(public["webhook"]["channels"][4]["botToken"], "");
    assert_eq!(public["webhook"]["channels"][4]["botTokenConfigured"], true);
    assert_eq!(public["webhook"]["channels"][4]["chatId"], "codey-topic");
    assert!(!public.to_string().contains("ntfy-access-secret"));
    assert!(!public.to_string().contains("optimizer-secret"));
    assert!(!public.to_string().contains("feishu-secret"));
    assert!(!public.to_string().contains("telegram-secret"));
    assert!(!public.to_string().contains("wecom-secret"));
    assert!(!public.to_string().contains("wechat-claw-secret"));
    assert!(!public.to_string().contains("wechat-context-secret"));
    assert!(!public.to_string().contains("legacy-secret"));
}

#[test]
fn renderer_prompt_optimization_reports_unsaved_mode_credentials() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("auth.json"),
        r#"{"auth_mode":"chatgpt","tokens":{"access_token":"fixture-token","account_id":"fixture-account"}}"#,
    )
    .unwrap();
    let config = CodeyConfig::default();
    let public = serde_json::to_value(redacted_config_at(&config, home.path(), &|_| None)).unwrap();
    assert_eq!(public["promptOptimization"]["mode"], "manual");
    assert_eq!(public["promptOptimization"]["apiKeyConfigured"], false);
    assert_ne!(public["promptOptimization"]["credentialsReady"], true);
    assert_eq!(
        public["promptOptimization"]["credentialsReadyByMode"],
        json!({"officialAccount": true, "currentProvider": true})
    );

    std::fs::remove_file(home.path().join("auth.json")).unwrap();
    let public = serde_json::to_value(redacted_config_at(&config, home.path(), &|_| None)).unwrap();
    assert_eq!(
        public["promptOptimization"]["credentialsReadyByMode"],
        json!({"officialAccount": false, "currentProvider": false})
    );
}

#[test]
fn renderer_prompt_optimization_response_omits_current_provider_env_key() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        r#"model_provider = "relay"

[model_providers.relay]
name = "Relay"
base_url = "https://relay.example/v1"
wire_api = "responses"
env_key = "CODEY_PROMPT_OPT_RESPONSE"
"#,
    )
    .unwrap();
    let secret = "sk-codey-opt-leak-response-ee55";
    let mut config = CodeyConfig::default();
    config.prompt_optimization.enabled = true;
    config.prompt_optimization.mode =
        crate::config::PROMPT_OPTIMIZATION_MODE_CURRENT_PROVIDER.to_string();
    config.prompt_optimization.model = "gpt-test".to_string();
    config.prompt_optimization.api_key = "optimizer-secret".to_string();

    let public = serde_json::to_value(redacted_config_at(&config, home.path(), &|name| {
        (name == "CODEY_PROMPT_OPT_RESPONSE").then(|| secret.to_string())
    }))
    .unwrap();

    let dumped = public.to_string();
    assert!(!dumped.contains(secret));
    assert!(!dumped.contains("optimizer-secret"));
    assert_eq!(public["promptOptimization"]["apiKey"], "");
    assert_eq!(public["promptOptimization"]["apiKeyConfigured"], true);
    assert_eq!(
        public["promptOptimization"]["currentProviderKeyStatus"],
        "ready"
    );
    assert_eq!(public["promptOptimization"]["credentialsReady"], true);
    assert_eq!(
        public["promptOptimization"]["credentialsReadyByMode"],
        json!({"officialAccount": false, "currentProvider": true})
    );
    assert_eq!(
        public["promptOptimization"]["currentProviderEnvKeyName"],
        "CODEY_PROMPT_OPT_RESPONSE"
    );
}

#[test]
fn inconclusive_official_auth_probe_keeps_active_third_party_provider() {
    let mut previous = CodeyConfig {
        default_model: "gpt-5.6-sol".to_string(),
        selected_models_by_provider: std::collections::BTreeMap::from([(
            "custom".into(),
            vec!["gpt-5.6-sol".into()],
        )]),
        ..CodeyConfig::default()
    };
    previous.attach_current_provider_snapshot(
        crate::model_ownership::CurrentProviderSnapshot::from_parts(
            "openai",
            "",
            "responses",
            true,
        ),
    );
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "custom",
        "https://relay.example/v1",
        "responses",
        false,
    )
    .into();

    let next = route_config_for_official_probe(
        &previous,
        &snapshot,
        OfficialAccountProfileStatus::Unknown {
            reason: "probe unavailable".to_string(),
        },
    )
    .unwrap();

    assert_eq!(next.current_provider_id(), Some("openai"));
    assert!(!next.official_account_available_this_launch);
    assert_eq!(
        next.official_account_status_this_launch,
        LaunchOfficialAccountStatus::Unknown
    );
    assert_eq!(next.default_model, "gpt-5.6-sol");
    let diagnostics =
        official_auth_route_diagnostics(&previous, &snapshot, "unknown", "third_party_provider");
    assert_eq!(diagnostics["currentProviderId"], "custom");
    assert_eq!(diagnostics["currentProviderOfficial"], false);
    assert_eq!(diagnostics["currentProviderIsThirdParty"], true);
}

#[test]
fn unavailable_official_auth_ignores_disabled_official_routes() {
    let mut official = ProviderProfile::new("OpenAI 官方直登");
    official.auth_mode = crate::config::AUTH_MODE_OFFICIAL_ACCOUNT.to_string();
    official.source_provider_id = Some("openai".to_string());
    official.enabled = false;
    official.normalize();
    let config = CodeyConfig {
        active_profile_id: official.id.clone(),
        profiles: vec![official],
        ..CodeyConfig::default()
    };

    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    )
    .into();
    let next = apply_unavailable_official_probe(config, &snapshot, "not logged in".into()).unwrap();

    assert!(!next.official_account_available_this_launch);
    assert_eq!(
        next.official_account_status_this_launch,
        LaunchOfficialAccountStatus::Unauthenticated
    );
    assert_eq!(next.profiles.len(), 1);
    assert!(!next.profiles[0].enabled);
}

#[tokio::test]
async fn settings_bridge_matches_the_redacted_config_contract() {
    let state = Arc::new(AppState::default());
    let mut config = state.config.read().await.clone();
    config.webhook.channels.push(NotificationChannelConfig {
        id: "bridge-feishu".to_string(),
        url: "https://open.feishu.cn/open-apis/bot/v2/hook/bridge-secret".to_string(),
        ..NotificationChannelConfig::default()
    });
    let mut expected = serde_json::to_value(redacted_config(&config)).unwrap();
    expected.as_object_mut().unwrap().insert(
        "currentProviderSnapshot".into(),
        json_current_provider_snapshot(&config),
    );
    *state.config.write().await = config;

    let actual = state
        .bridge_request("/settings/get".to_string(), json!({}))
        .await;

    assert_eq!(actual, expected);
    assert!(!actual.to_string().contains("bridge-secret"));
}

#[tokio::test]
async fn backend_health_bridge_avoids_runtime_status_collection() {
    let state = Arc::new(AppState::default());

    let actual = state
        .bridge_request("/backend/health".to_string(), json!({}))
        .await;

    assert_eq!(actual, json!({"status": "ok"}));
}

#[tokio::test]
async fn renderer_api_keeps_notification_secrets_without_reveal_commands() {
    let state = Arc::new(AppState::default());
    state.config.write().await.prompt_optimization.api_key = "optimizer-secret".to_string();
    state
        .config
        .write()
        .await
        .webhook
        .channels
        .push(NotificationChannelConfig {
            id: "telegram-1".to_string(),
            kind: crate::notifications::NotificationChannelKind::Telegram,
            bot_token: "telegram-secret".to_string(),
            chat_id: "-100123".to_string(),
            ..NotificationChannelConfig::default()
        });

    let result = invoke_api(
        &state,
        "reveal_notification_channel",
        json!({ "channelId": "telegram-1" }),
    )
    .await;
    assert_eq!(result["status"], "failed");
    assert!(
        result["message"]
            .as_str()
            .unwrap()
            .contains("未知 Codey API 命令")
    );
    assert!(!result.to_string().contains("optimizer-secret"));
    assert!(!result.to_string().contains("telegram-secret"));
}

#[tokio::test]
async fn testing_an_incomplete_notification_draft_does_not_save_it() {
    let state = Arc::new(AppState::default());
    let before = state.config.read().await.clone();

    let result = invoke_api(
        &state,
        "test_notification_channel",
        json!({
            "channel": {
                "id": "incomplete-telegram",
                "kind": "telegram",
                "enabled": true,
                "botToken": "",
                "chatId": ""
            }
        }),
    )
    .await;

    assert_eq!(result["status"], "failed");
    assert_eq!(*state.config.read().await, before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_concurrent_config_saves_are_rejected_without_diverging_disk_and_memory() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig::default();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let save_count = 8;
    let barrier = Arc::new(tokio::sync::Barrier::new(save_count + 1));
    let tasks = (0..save_count)
        .map(|index| {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            let mut input = initial.clone();
            input.user_scripts = vec![format!("// concurrent save {index}")];
            tokio::spawn(async move {
                barrier.wait().await;
                save_codey_config(&state, input).await
            })
        })
        .collect::<Vec<_>>();

    barrier.wait().await;
    let mut successes = 0;
    let mut conflicts = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => successes += 1,
            Err(error) => {
                assert!(error.contains("已被其他操作更新"));
                conflicts += 1;
            }
        }
    }

    assert_eq!(successes, 1);
    assert_eq!(conflicts, save_count - 1);
    let memory = state.config.read().await.clone();
    let disk = state.store.load().unwrap();
    assert_eq!(disk, memory);
    assert_eq!(memory.settings_revision, 1);
    assert_eq!(memory.user_scripts.len(), 1);
}

#[tokio::test]
async fn request_log_save_without_a_running_router_reports_not_applicable_without_restart() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig::default();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut input = initial;
    input.route_request_log.enabled = true;
    input.route_request_log.backend = crate::config::RouteRequestLogBackend::Sqlite;

    let response = save_codey_config(&state, input).await.unwrap();

    assert_eq!(response["status"], "ok");
    assert_eq!(response["restartRequired"], false);
    assert_eq!(response["routeRequestLogHotReloaded"], false);
    assert_eq!(response["routeRequestLogHealth"], "not_applicable");
    assert!(response["routeRequestLogHotReloadError"].is_null());
}

#[tokio::test]
async fn request_log_hot_reload_reports_superseded_config() {
    let state = Arc::new(AppState::default());
    let previous = state.config.read().await.clone();
    state.config.write().await.route_request_log.enabled = !previous.route_request_log.enabled;

    let outcome = hot_reload_runtime_request_log_locked(&state, &previous).await;

    assert_eq!(outcome.health(), "superseded");
    assert_eq!(
        outcome.error(),
        Some("Codey 设置在请求日志热更新前已被更新；已跳过过期配置")
    );
}

#[tokio::test]
async fn disabled_local_router_keeps_route_config_read_only_without_blocking_other_settings() {
    let directory = tempfile::tempdir().unwrap();
    let store = ConfigStore::new(directory.path().join("config.json"));
    let initial = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    };
    store.save(&initial).unwrap();
    let state = Arc::new(AppState {
        store,
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });

    let mut unrelated = initial;
    unrelated.slim_codex_pet = !unrelated.slim_codex_pet;
    save_codey_config_locked(&state, CodeyConfigSaveInput::complete(unrelated))
        .await
        .unwrap();
    let saved = state.config.read().await.clone();
    assert!(!saved.local_router_enabled);
    assert!(!saved.slim_codex_pet);
    assert_eq!(state.store.load().unwrap(), saved);

    let mut route_edit = saved.clone();
    route_edit.active_profile_id = "must-not-persist".to_string();
    save_codey_config_locked(&state, CodeyConfigSaveInput::complete(route_edit))
        .await
        .unwrap();
    let after_route_edit = state.config.read().await.clone();
    assert_eq!(after_route_edit.active_profile_id, saved.active_profile_id);
    assert!(!after_route_edit.local_router_enabled);
    assert_eq!(state.store.load().unwrap(), after_route_edit);

    let mut reenabled = after_route_edit.clone();
    reenabled.local_router_enabled = true;
    save_codey_config_locked(&state, CodeyConfigSaveInput::complete(reenabled))
        .await
        .unwrap();
    let reenabled = state.config.read().await.clone();
    assert!(!reenabled.local_router_enabled);
    assert_eq!(reenabled.profiles[0].name, saved.profiles[0].name);
    assert_eq!(state.store.load().unwrap(), reenabled);
}

#[tokio::test]
async fn disabled_local_router_skips_automatic_route_import_without_writing() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    };
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });

    assert!(!ensure_default_route_imported(&state).await);
    assert_eq!(*state.config.read().await, initial);
    assert!(!state.store.path().exists());
}

#[tokio::test]
async fn native_model_cache_without_saved_route_does_not_block_settings_or_reenable() {
    for provider_id in ["external-provider", "openai"] {
        let directory = tempfile::tempdir().unwrap();
        let mut initial = CodeyConfig {
            local_router_enabled: false,
            ..CodeyConfig::default()
        };
        initial.upstream_models_by_provider.insert(
            provider_id.into(),
            vec!["gpt-5.5".into(), "native-model".into()],
        );
        initial
            .selected_models_by_provider
            .insert(provider_id.into(), vec!["gpt-5.5".into()]);
        let initial = initial.normalize();
        let state = Arc::new(AppState {
            store: ConfigStore::new(directory.path().join("config.json")),
            config: RwLock::new(initial.clone()),
            ..AppState::default()
        });
        let mut unrelated = initial.clone();
        unrelated.slim_codex_pet = !unrelated.slim_codex_pet;
        save_codey_config_locked(&state, CodeyConfigSaveInput::complete(unrelated))
            .await
            .unwrap();
        let saved = state.config.read().await.clone();
        assert_eq!(saved.profiles, initial.profiles);
        assert_eq!(
            saved.selected_models_by_provider,
            initial.selected_models_by_provider
        );
        assert_eq!(
            saved.upstream_models_by_provider,
            initial.upstream_models_by_provider
        );
        assert_eq!(state.store.load().unwrap(), saved);

        let mut reenabled = saved;
        reenabled.local_router_enabled = true;
        save_codey_config_locked(&state, CodeyConfigSaveInput::complete(reenabled))
            .await
            .unwrap();
        let reenabled = state.config.read().await.clone();
        assert!(!reenabled.local_router_enabled);
        assert_eq!(reenabled.profiles, initial.profiles);
        assert_eq!(state.store.load().unwrap(), reenabled);
    }
}

#[tokio::test]
async fn legacy_save_without_local_router_field_preserves_disabled_state() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    };
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut payload = serde_json::to_value(initial).unwrap();
    payload
        .as_object_mut()
        .unwrap()
        .remove("localRouterEnabled");
    payload["slimCodexPet"] = json!(false);

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    let saved = state.config.read().await;
    assert!(!saved.local_router_enabled);
    assert!(!saved.slim_codex_pet);
}

#[tokio::test]
async fn legacy_save_without_subagent_roles_preserves_differentiated_roles() {
    let directory = tempfile::tempdir().unwrap();
    let mut initial = CodeyConfig::default();
    initial
        .subagent_roles
        .get_mut("codey_worker")
        .unwrap()
        .model = "worker-specialized".to_string();
    initial
        .subagent_roles
        .get_mut("codey_reviewer")
        .unwrap()
        .reasoning_effort = "ultra".to_string();
    let expected_roles = initial.subagent_roles.clone();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut payload = serde_json::to_value(initial).unwrap();
    payload.as_object_mut().unwrap().remove("subagentRoles");
    payload["slimCodexPet"] = json!(false);

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    let saved = state.config.read().await;
    assert_eq!(saved.subagent_roles, expected_roles);
    assert!(!saved.slim_codex_pet);
}

#[tokio::test]
async fn legacy_subagent_scalars_update_only_the_default_role() {
    let directory = tempfile::tempdir().unwrap();
    let mut initial = CodeyConfig::default();
    initial
        .subagent_roles
        .get_mut("codey_worker")
        .unwrap()
        .model = "worker-specialized".to_string();
    let expected_worker = initial.subagent_roles["codey_worker"].clone();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut payload = serde_json::to_value(initial).unwrap();
    let fields = payload.as_object_mut().unwrap();
    fields.remove("subagentRoles");
    fields.insert("subagentModel".to_string(), json!("legacy-default"));
    fields.insert("subagentReasoningEffort".to_string(), json!("high"));

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    let saved = state.config.read().await;
    assert_eq!(saved.subagent_roles["codey_worker"], expected_worker);
    assert_eq!(
        saved.subagent_roles[SUBAGENT_ROLE_DEFAULT].model,
        "legacy-default"
    );
    assert_eq!(
        saved.subagent_roles[SUBAGENT_ROLE_DEFAULT].reasoning_effort,
        "high"
    );
    assert_eq!(saved.subagent_model, "legacy-default");
    assert_eq!(saved.subagent_reasoning_effort, "high");
}

#[tokio::test]
async fn codex_launch_proxy_saves_after_validation() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig::default();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    // 带凭据的地址交给本地认证中继，允许保存。
    let mut payload = serde_json::to_value(&initial).unwrap();
    payload["codexLaunchProxy"] = json!(" http://user:pass@127.0.0.1:7890 ");

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    assert_eq!(
        state.config.read().await.codex_launch_proxy,
        "http://user:pass@127.0.0.1:7890"
    );

    // 第一次保存已推进 settings_revision，从当前配置重建请求。
    let current = state.config.read().await.clone();
    let mut payload = serde_json::to_value(&current).unwrap();
    payload["codexLaunchProxy"] = json!(" socks5h://127.0.0.1 ");
    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "failed");
    assert!(result["message"].as_str().unwrap().contains("启动代理"));
}

#[tokio::test]
async fn partial_subagent_role_payload_merges_with_existing_roles() {
    let directory = tempfile::tempdir().unwrap();
    let mut initial = CodeyConfig::default();
    initial
        .subagent_roles
        .get_mut("codey_reviewer")
        .unwrap()
        .model = "research-specialized".to_string();
    let expected_reviewer = initial.subagent_roles["codey_reviewer"].clone();
    let expected_default = initial.subagent_roles[SUBAGENT_ROLE_DEFAULT].clone();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut payload = serde_json::to_value(initial).unwrap();
    payload["subagentRoles"] = json!({
        "codey_worker": {
            "model": "worker-updated",
            "reasoningEffort": "max"
        }
    });

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    let saved = state.config.read().await;
    assert_eq!(saved.subagent_roles["codey_reviewer"], expected_reviewer);
    assert_eq!(
        saved.subagent_roles[SUBAGENT_ROLE_DEFAULT],
        expected_default
    );
    assert_eq!(saved.subagent_roles["codey_worker"].model, "worker-updated");
    assert_eq!(saved.subagent_roles["codey_worker"].reasoning_effort, "max");
}

#[tokio::test]
async fn custom_role_matrix_persists_official_models_for_the_current_provider() {
    let directory = tempfile::tempdir().unwrap();
    let mut initial = CodeyConfig::default();
    initial.attach_current_provider_snapshot(
        crate::model_ownership::CurrentProviderSnapshot::from_parts(
            "relay",
            "https://relay.example/v1",
            "responses",
            false,
        ),
    );
    let list_key = initial.current_model_list_key().unwrap().to_string();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let mut payload = serde_json::to_value(initial).unwrap();
    payload["subagentRoles"] = json!({
        "codey_explorer": {
            "model": "gpt-5.6-luna",
            "reasoningEffort": "low"
        },
        "codey_reviewer": {
            "model": "gpt-5.6-terra",
            "reasoningEffort": "high"
        },
        "codey_worker": {
            "model": "gpt-5.6-terra",
            "reasoningEffort": "max"
        },
        "default": {
            "model": "gpt-5.6-terra",
            "reasoningEffort": "low"
        }
    });

    let result = invoke_api(&state, "save_codey_config", json!({ "config": payload })).await;

    assert_eq!(result["status"], "ok");
    let saved = state.config.read().await.clone();
    assert_eq!(
        saved.subagent_roles["codey_explorer"],
        SubagentRoleConfig::new("gpt-5.6-luna", "low")
    );
    assert_eq!(
        saved.subagent_roles["codey_reviewer"],
        SubagentRoleConfig::new("gpt-5.6-terra", "high")
    );
    assert_eq!(
        saved.subagent_roles["codey_worker"],
        SubagentRoleConfig::new("gpt-5.6-terra", "max")
    );
    assert_eq!(
        saved.declared_official_models_by_provider[&list_key],
        ["gpt-5.6-luna", "gpt-5.6-terra"]
    );
    assert_eq!(
        saved.upstream_models_by_provider[&list_key],
        ["gpt-5.6-luna", "gpt-5.6-terra"]
    );
    assert!(!saved.selected_models_by_provider.contains_key(&list_key));
    assert!(
        !saved
            .manual_third_party_models_by_provider
            .contains_key(&list_key)
    );
    let mut loaded = state.store.load().unwrap();
    loaded.current_provider_snapshot = saved.current_provider_snapshot.clone();
    loaded.official_account_available_this_launch = saved.official_account_available_this_launch;
    loaded.official_account_status_this_launch = saved.official_account_status_this_launch;
    assert_eq!(loaded, saved);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watcher_join_does_not_hold_the_config_write_lock() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig::default();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (shutdown_seen_tx, shutdown_seen_rx) = oneshot::channel();
    let release = Arc::new(Notify::new());
    let watcher_release = Arc::clone(&release);
    let watcher_task = tokio::spawn(async move {
        let _ = shutdown_rx.await;
        let _ = shutdown_seen_tx.send(());
        watcher_release.notified().await;
    });
    *state.waiting_watcher_shutdown.lock().await = Some(shutdown_tx);
    *state.waiting_watcher_task.lock().await = Some(watcher_task);

    let mut input = initial;
    input.slim_codex_pet = !input.slim_codex_pet;
    let save_state = Arc::clone(&state);
    let save_task = tokio::spawn(async move { save_codey_config(&save_state, input).await });
    tokio::time::timeout(Duration::from_secs(1), shutdown_seen_rx)
        .await
        .expect("watcher shutdown should start")
        .unwrap();

    let config_guard =
        tokio::time::timeout(Duration::from_millis(100), state.config_write_lock.lock())
            .await
            .expect("watcher join must happen after releasing the config write lock");
    drop(config_guard);
    release.notify_one();
    save_task.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_sync_does_not_block_config_writes_or_commit_a_stale_result() {
    let directory = tempfile::tempdir().unwrap();
    let initial = CodeyConfig::default();
    let state = Arc::new(AppState {
        store: ConfigStore::new(directory.path().join("config.json")),
        config: RwLock::new(initial.clone()),
        ..AppState::default()
    });
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let sync_state = Arc::clone(&state);
    let sync_task = tokio::spawn(async move {
        sync_provider_state_with(&sync_state, move |mut config| {
            started_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            config.default_model = "stale-model".to_string();
            let mut status = codex_provider::status_from_config(&config);
            status.changed = true;
            Ok((config, status))
        })
        .await
    });
    started_rx.await.unwrap();

    let mut settings = initial;
    settings.slim_codex_pet = !settings.slim_codex_pet;
    let config_guard =
        tokio::time::timeout(Duration::from_millis(500), state.config_write_lock.lock())
            .await
            .expect("provider inspection must not hold the config write lock");
    save_codey_config_locked(&state, CodeyConfigSaveInput::complete(settings))
        .await
        .unwrap();
    drop(config_guard);
    release_tx.send(()).unwrap();

    let error = sync_task.await.unwrap().unwrap_err();
    assert!(error.contains("已忽略过期"));
    let memory = state.config.read().await.clone();
    let disk = state.store.load().unwrap();
    assert_eq!(disk, memory);
    assert_ne!(memory.default_model, "stale-model");
    assert_eq!(memory.settings_revision, 1);
}

#[test]
fn model_sync_can_defer_catalog_refresh_until_a_model_is_selectable() {
    assert!(!should_refresh_model_catalog(
        &model_catalog::ModelSelectionState::default()
    ));

    let mut state = model_catalog::ModelSelectionState::default();
    state.third_party_models.push("provider-model".to_string());
    assert!(should_refresh_model_catalog(&state));
}

#[cfg(windows)]
#[test]
fn selected_codex_app_path_requires_a_desktop_executable() {
    let directory = tempfile::tempdir().unwrap();
    assert!(validate_codex_app_path(directory.path().to_str().unwrap()).is_err());

    let executable = directory.path().join("Codex.exe");
    fs::write(&executable, []).unwrap();
    write_codex_app_package(directory.path());
    assert_eq!(
        validate_codex_app_path(directory.path().to_str().unwrap()).unwrap(),
        directory.path()
    );
}

#[cfg(windows)]
#[test]
fn selected_codex_app_path_accepts_a_custom_install_root() {
    let directory = tempfile::tempdir().unwrap();
    let install_root = directory.path().join("D drive").join("OpenAI Codex");
    let current = install_root.join("versions").join("current");
    fs::create_dir_all(&current).unwrap();
    fs::write(current.join("ChatGPT.exe"), []).unwrap();
    write_codex_app_package(&current);

    assert_eq!(
        validate_codex_app_path(install_root.to_str().unwrap()).unwrap(),
        current
    );
}

#[cfg(windows)]
fn write_codex_app_package(app_dir: &std::path::Path) {
    let package_dir = app_dir.join("resources").join("app");
    fs::create_dir_all(&package_dir).unwrap();
    fs::write(
        package_dir.join("package.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "openai-codex-electron",
            "productName": "Codex",
            "version": "26.924.22138"
        }))
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn app_state_preserves_the_first_shutdown_reason() {
    let state = AppState::default();

    state.request_shutdown();
    state.request_shutdown();

    assert_eq!(
        state.wait_for_shutdown().await,
        AppShutdownReason::CodexExited
    );
}

#[tokio::test]
async fn shutdown_signal_wakes_every_waiter_without_losing_the_reason() {
    let state = Arc::new(AppState::default());
    let waiters = (0..8)
        .map(|_| {
            let state = state.clone();
            tokio::spawn(async move { state.wait_for_shutdown().await })
        })
        .collect::<Vec<_>>();
    tokio::task::yield_now().await;

    state.request_shutdown();

    for waiter in waiters {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), waiter)
                .await
                .expect("shutdown waiter timed out")
                .expect("shutdown waiter panicked"),
            AppShutdownReason::CodexExited
        );
    }
}

#[test]
fn refreshed_store_codex_app_path_only_persists_migrated_store_packages() {
    let current = Path::new(
        r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1201.5006.0_x64__2p2nqsd0c76g0\app",
    );
    assert_eq!(refreshed_store_codex_app_path_to_persist("", current), None);
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(
            r"D:\OpenAI Codex",
            Path::new(r"D:\OpenAI Codex\versions\current"),
        ),
        None
    );

    let old_dir =
        r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1123.13983.0_x64__2p2nqsd0c76g0\app";
    let old_exe = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1123.13983.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(old_dir, current).as_deref(),
        Some(current.to_string_lossy().as_ref())
    );
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(old_exe, current).as_deref(),
        Some(current.to_string_lossy().as_ref())
    );

    let temp = tempfile::tempdir().unwrap();
    let live_dir = temp
        .path()
        .join("OpenAI.Codex_26.1201.5006.0_x64__2p2nqsd0c76g0")
        .join("app");
    let live_exe = live_dir.join("ChatGPT.exe");
    std::fs::create_dir_all(&live_dir).unwrap();
    std::fs::write(&live_exe, []).unwrap();
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(&live_dir.to_string_lossy(), &live_dir),
        None
    );
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(&live_exe.to_string_lossy(), &live_dir),
        None
    );

    // Same version whose saved executable path disappeared still updates to the resolved app dir.
    std::fs::remove_file(&live_exe).unwrap();
    assert_eq!(
        refreshed_store_codex_app_path_to_persist(&live_exe.to_string_lossy(), &live_dir)
            .as_deref(),
        Some(live_dir.to_string_lossy().as_ref())
    );
}

#[tokio::test]
async fn session_safety_bridge_rejects_wrong_types() {
    let state = Arc::new(AppState::default());
    for (route, payload, name) in [
        (
            "/session/export/chunk",
            json!({"transferId":1,"offset":0}),
            "transferId",
        ),
        (
            "/session/export/start",
            json!({"sessionId":false}),
            "sessionId",
        ),
        (
            "/session/export/finish",
            json!({"transferId":null}),
            "transferId",
        ),
        (
            "/session/import/abort",
            json!({"transferId":{}}),
            "transferId",
        ),
        (
            "/session/import/chunk",
            json!({"transferId":"x","offset":0,"data":1}),
            "data",
        ),
        (
            "/session/import/chunk",
            json!({"transferId":"x","offset":"0","data":"eA=="}),
            "offset",
        ),
        (
            "/session/import/finish",
            json!({"transferId":"x","projectPath":[]}),
            "projectPath",
        ),
        (
            "/session/delete",
            json!({"sessionId":"x","title":42}),
            "title",
        ),
        ("/session/stats", json!({"sessionId":null}), "sessionId"),
        (
            "/session/delete-messages",
            json!({"sessionId":"x","messageIds":[],"restartCodex":"true"}),
            "restartCodex",
        ),
        (
            "/session/timestamps",
            json!({"sessionIds":null}),
            "sessionIds",
        ),
    ] {
        let result = state.bridge_request(route.into(), payload).await;
        assert_eq!(result["code"], "invalid_argument", "{route}: {result}");
        assert!(result["message"].as_str().unwrap().contains(name));
    }
}

#[tokio::test]
async fn session_safety_titles_are_atomic_and_bounded() {
    let state = Arc::new(AppState::default());
    let good = json!({"sessionId":"local:a","title":"会话"});
    for titles in [
        json!([good, {"sessionId":"b","title":false}]),
        json!([good, {"sessionId":"local: ","title":"b"}]),
        json!([good, {"sessionId":"b","title":" "}]),
        json!(vec![good.clone(); 4097]),
    ] {
        let result = state
            .bridge_request("/session/titles".into(), json!({"titles":titles}))
            .await;
        assert_eq!(result["code"], "invalid_argument");
        assert!(state.session_titles.read().await.is_empty());
    }
    let titles: Vec<_> = (0..4096)
        .map(|i| json!({"sessionId":format!("local:{i}"),"title":"会话"}))
        .collect();
    let result = state
        .bridge_request("/session/titles".into(), json!({"titles":titles}))
        .await;
    assert_eq!(result, json!({"status":"ok"}));
    assert_eq!(state.session_titles.read().await["0"], "会话");
}

#[tokio::test]
async fn session_queries_reject_invalid_bridge_ids_before_lookup() {
    let state = Arc::new(AppState::default());
    let too_long = "会".repeat(MAX_BRIDGE_ID_BYTES / 3 + 1);
    for (route, payload) in [
        ("/session/stats", json!({"threadId":"wrong-field"})),
        ("/session/stats", json!({"sessionId":7})),
        ("/session/stats", json!({"sessionId":too_long})),
        ("/session/last-model-request", json!({"sessionId":false})),
        (
            "/session/completion-state",
            json!({"sessionId":"valid", "turnId":[]}),
        ),
        ("/session/timestamps", json!({"sessionIds":["valid", 7]})),
        ("/session/timestamps", json!({"sessionIds":[too_long]})),
    ] {
        let result = state.bridge_request(route.into(), payload).await;
        assert_eq!(result["status"], "failed", "{route}: {result}");
        assert_eq!(result["code"], "invalid_argument", "{route}: {result}");
    }
}

#[tokio::test]
async fn refreshed_windows_store_path_updates_codey_config_without_overwriting_a_new_selection() {
    let directory = tempfile::tempdir().unwrap();
    let state = AppState::with_store(ConfigStore::new(directory.path().join("config.json")));
    let mut config = state.config.read().await.clone();
    config.codex_app_path = "old".into();
    config.settings_revision = 7;
    state.store.save(&config).unwrap();
    *state.config.write().await = config;
    persist_refreshed_windows_codex_app_path(&state, "old", "refreshed".into()).await;
    persist_refreshed_windows_codex_app_path(&state, "old", "stale update".into()).await;
    let saved = state.store.load().unwrap();
    assert_eq!(saved.codex_app_path, "refreshed");
    assert_eq!(saved.settings_revision, 8);
    assert_eq!(*state.config.read().await, saved);
}
