use super::*;

#[test]
fn model_context_policy_validates_budgets_membership_and_restart() {
    use crate::config::ModelContextConfig;
    let policy = ModelContextConfig {
        context_window_tokens: 100_000,
        auto_compact_token_limit: Some(80_000),
        reserve_output_tokens: Some(12_345),
    };
    assert!(policy.validate().is_ok());
    for invalid in [
        ModelContextConfig {
            context_window_tokens: 0,
            ..policy.clone()
        },
        ModelContextConfig {
            context_window_tokens: 10_000_001,
            ..policy.clone()
        },
        ModelContextConfig {
            reserve_output_tokens: Some(100_000),
            ..policy.clone()
        },
        ModelContextConfig {
            reserve_output_tokens: Some(0),
            ..policy.clone()
        },
        ModelContextConfig {
            auto_compact_token_limit: Some(0),
            ..policy.clone()
        },
        ModelContextConfig {
            auto_compact_token_limit: Some(87_001),
            ..policy.clone()
        },
    ] {
        assert!(invalid.validate().is_err());
    }
    let mut config = CodeyConfig::default();
    let before = config.clone();
    let requested = BTreeMap::from([("model".into(), policy.clone())]);
    assert!(set_model_contexts(&mut config, "route", Some(&requested), &[]).is_err());
    assert_eq!(config, before);
    set_model_contexts(&mut config, "route", Some(&requested), &["Model".into()]).unwrap();
    assert_eq!(config.model_context("route", "MODEL"), Some(&policy));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &before, &config
    ));
    let encoded = serde_json::to_value(&config).unwrap();
    assert_eq!(
        encoded["modelContextByProvider"]["route"]["Model"]["contextWindowTokens"],
        100_000
    );
    config.retain_1m_context_models("route", &[]);
    assert!(config.model_context_by_provider["route"].is_empty());
    config.local_router_enabled = false;
    set_model_contexts(&mut config, "route", Some(&requested), &["Model".into()]).unwrap();
    assert_eq!(config.model_context("route", "MODEL"), Some(&policy));
    assert!(set_model_contexts(&mut config, "route", Some(&BTreeMap::new()), &[]).is_ok());
}

#[test]
fn context_capability_validates_membership_and_sync_preserves_intersection() {
    let home = tempfile::tempdir().unwrap();
    let route = configured_route("route", Some("kept"));
    let mut config = CodeyConfig {
        profiles: vec![route],
        active_profile_id: "route".into(),
        ..CodeyConfig::default()
    };
    let available = vec!["kept".into(), "removed".into()];
    set_supports_1m_context_models(&mut config, "route", Some(&available), &available).unwrap();
    assert!(
        set_supports_1m_context_models(&mut config, "route", Some(&["unknown".into()]), &available)
            .is_err()
    );
    let config = config_with_provider_model_sync(
        &config,
        "route",
        vec!["kept".into(), "new".into()],
        home.path(),
    );
    assert_eq!(
        config.supports_1m_context_by_provider["route"],
        vec!["kept"]
    );
}

#[test]
fn disabled_route_is_absent_from_renderer_catalog() {
    let mut route = configured_route("route", Some("model"));
    route.enabled = false;
    let config = CodeyConfig {
        local_router_enabled: true,
        profiles: vec![route],
        selected_models_by_provider: BTreeMap::from([("route".into(), vec!["model".into()])]),
        ..CodeyConfig::default()
    };
    assert!(renderer_route_model_catalog(&config, &Default::default()).is_empty());
    let state = current_model_state(&config).unwrap();
    assert!(state.third_party_models.is_empty());
    assert_eq!(state.default_model, "");
    assert!(
        !state
            .official_model_ids
            .iter()
            .any(|model| crate::model_id::equal(model, "model"))
    );
}

#[test]
fn model_state_fallback_reads_the_enabled_routes_models() {
    let mut disabled = configured_route("disabled", Some("old-model"));
    disabled.enabled = false;
    let enabled = configured_route("enabled", Some("live-model"));
    let config = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: disabled.id.clone(),
        profiles: vec![disabled, enabled],
        selected_models_by_provider: BTreeMap::from([
            ("disabled".into(), vec!["old-model".into()]),
            ("enabled".into(), vec!["live-model".into()]),
        ]),
        upstream_models_by_provider: BTreeMap::from([
            ("disabled".into(), vec!["old-model".into()]),
            ("enabled".into(), vec!["live-model".into()]),
        ]),
        ..CodeyConfig::default()
    };

    let state = current_model_state(&config).unwrap();

    assert_eq!(state.third_party_models, ["live-model"]);
    assert_eq!(state.upstream_models, ["live-model"]);
}

fn configured_route(id: &str, model: Option<&str>) -> ProviderProfile {
    let mut profile = ProviderProfile::new(id);
    profile.id = id.to_string();
    profile.base_url = format!("https://{id}.example/v1");
    profile.api_key = format!("{id}-key");
    profile.api_key_configured = true;
    if model.is_none() {
        profile.name = format!("{id}-without-models");
    }
    profile.normalize();
    profile
}

#[test]
fn native_model_state_and_subagent_defaults_follow_only_the_current_provider() {
    let home = tempfile::tempdir().unwrap();
    let route_a = configured_route("route-a", Some("model-a"));
    let route_b = configured_route("route-b", Some("model-b"));
    let config = CodeyConfig {
        local_router_enabled: false,
        active_profile_id: route_b.id.clone(),
        profiles: vec![route_a, route_b],
        selected_models_by_provider: BTreeMap::from([
            ("route-a".into(), vec!["model-a".into()]),
            ("route-b".into(), vec!["model-b".into()]),
        ]),
        upstream_models_by_provider: BTreeMap::from([
            ("route-a".into(), vec!["model-a".into()]),
            ("route-b".into(), vec!["model-b".into()]),
        ]),
        subagent_model: "route-b/model-b".into(),
        subagent_roles: crate::config::uniform_subagent_roles("route-b/model-b", "high"),
        ..CodeyConfig::default()
    }
    .normalize();
    let provider = codex_provider::CurrentProvider {
        id: "route-a".into(),
        name: "Current route".into(),
        official: false,
        supports_remote_compaction: false,
        base_url: "https://route-a.example/v1".into(),
        ..Default::default()
    };

    let state = native_model_state_for_provider(&config, &provider, home.path()).unwrap();

    assert_eq!(state.third_party_models, ["model-a"]);
    assert_eq!(state.upstream_models, ["model-a"]);
    assert!(
        !state
            .third_party_models
            .iter()
            .any(|model| model == "model-b")
    );
}

#[test]
fn native_model_state_resolves_a_leftover_default_alias() {
    let home = tempfile::tempdir().unwrap();
    let provider = codex_provider::CurrentProvider {
        id: "relay".into(),
        name: "Relay".into(),
        official: false,
        supports_remote_compaction: false,
        base_url: "https://relay.example/v1".into(),
        ..Default::default()
    };
    let config = CodeyConfig {
        local_router_enabled: false,
        default_model: "openai/gpt-6-astra".into(),
        selected_models_by_provider: BTreeMap::from([(
            "relay".into(),
            vec!["gpt-5.6-sol".into(), "gpt-6-astra".into()],
        )]),
        upstream_models_by_provider: BTreeMap::from([(
            "relay".into(),
            vec!["gpt-5.6-sol".into(), "gpt-6-astra".into()],
        )]),
        ..CodeyConfig::default()
    };

    let state = native_model_state_for_provider(&config, &provider, home.path()).unwrap();

    assert_eq!(state.third_party_models, ["gpt-5.6-sol", "gpt-6-astra"]);
    assert_eq!(state.default_model, "gpt-6-astra");
}

#[test]
fn disabled_native_provider_returns_an_explicit_empty_renderer_catalog() {
    let home = tempfile::tempdir().unwrap();
    let mut route = configured_route("route-a", Some("model-a"));
    route.enabled = false;
    let provider = codex_provider::CurrentProvider {
        id: route.id.clone(),
        name: route.name.clone(),
        official: false,
        supports_remote_compaction: false,
        base_url: route.base_url.clone(),
        ..Default::default()
    };
    let config = CodeyConfig {
        local_router_enabled: false,
        profiles: vec![route],
        selected_models_by_provider: BTreeMap::from([(
            provider.id.clone(),
            vec!["model-a".into()],
        )]),
        ..CodeyConfig::default()
    };

    let state = native_model_state_for_provider(&config, &provider, home.path()).unwrap();
    assert_eq!(state, Default::default());

    std::fs::write(home.path().join("config.toml"), "model_provider = 'route-a'\n[model_providers.route-a]\nbase_url = 'https://route-a.example/v1'\n").unwrap();
    let catalog = renderer_model_catalog_value_at(&config, &state, home.path());
    assert_eq!(catalog["status"], "ok");
    assert_eq!(catalog["clear_models"], true);
    assert_eq!(catalog["models"], json!([]));
}

#[test]
fn native_model_selection_updates_current_provider_models_without_route_edits() {
    let home = tempfile::tempdir().unwrap();
    let route = configured_route("route-a", None);
    let provider = codex_provider::CurrentProvider {
        id: "route-a".into(),
        name: "Current route".into(),
        official: false,
        supports_remote_compaction: false,
        base_url: route.base_url.clone(),
        ..Default::default()
    };
    let config = CodeyConfig {
        local_router_enabled: false,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        upstream_models_by_provider: BTreeMap::from([(
            "route-a".into(),
            vec!["model-a".into(), "model-b".into()],
        )]),
        subagent_model: "route-a/model-a".into(),
        subagent_roles: crate::config::uniform_subagent_roles("route-a/model-a", "high"),
        ..CodeyConfig::default()
    }
    .normalize();

    let mut selected = config_with_native_selected_models(
        &config,
        &provider,
        &[],
        &[],
        &["model-b".into()],
        &[],
        &[],
    )
    .unwrap();
    let state = native_model_state_for_provider(&selected, &provider, home.path()).unwrap();
    selected = selected.normalize();

    assert_eq!(selected.profiles, config.profiles);
    assert_eq!(
        selected.upstream_models_by_provider["route-a"],
        ["model-a", "model-b"]
    );
    assert_eq!(selected.selected_models_by_provider["route-a"], ["model-b"]);
    assert_eq!(state.third_party_models, ["model-b"]);
}

#[test]
fn native_official_model_selection_keeps_selection_official_only() {
    let provider = codex_provider::CurrentProvider {
        id: "openai".into(),
        name: "OpenAI".into(),
        official: true,
        supports_remote_compaction: true,
        base_url: String::new(),
        ..Default::default()
    };
    let config = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    }
    .normalize();

    let selected = config_with_native_selected_models(
        &config,
        &provider,
        &["gpt-6-astra".into(), "gpt-5.6-sol".into()],
        &["gpt-5.6-sol".into()],
        &[],
        &[],
        &[],
    )
    .unwrap();

    assert_eq!(
        selected.selected_models_by_provider["openai"],
        ["gpt-6-astra", "gpt-5.6-sol"]
    );
    let home = tempfile::tempdir().unwrap();
    let model_state = native_model_state_for_provider(&selected, &provider, home.path()).unwrap();
    let catalog = renderer_model_catalog_value_at(&selected, &model_state, home.path());
    let expected_models = model_catalog::default_official_model_slugs()
        .into_iter()
        .filter(|model| model != "gpt-5.6-terra" && model != "gpt-5.6-luna")
        .collect::<Vec<_>>();
    assert_eq!(catalog["native_selection_only"], true);
    assert_eq!(catalog["models"], json!(expected_models));
    assert!(catalog.get("model_provider").is_none());
    assert!(
        catalog["model_metadata"][0]
            .get("route_provider_id")
            .is_none()
    );
    assert!(
        config_with_native_selected_models(
            &config,
            &provider,
            &["gpt-6-astra".into(), "gpt-5.6-sol".into()],
            &["gpt-5.6-sol".into()],
            &["custom-model".into()],
            &[],
            &[],
        )
        .unwrap_err()
        .contains("官方线路不支持添加第三方模型")
    );
}

#[test]
fn official_selection_updates_exclusions_without_hiding_models_newer_than_the_ui_snapshot() {
    let mut config = CodeyConfig::default();
    let available = vec![
        "gpt-6-astra".into(),
        "gpt-5.6-sol".into(),
        "future-official-model".into(),
    ];
    let known = vec!["gpt-6-astra".into(), "gpt-5.6-sol".into()];

    apply_official_model_selection(
        &mut config,
        "openai",
        &available,
        &["gpt-5.6-sol".into()],
        Some(&known),
    )
    .unwrap();

    assert_eq!(
        config.excluded_official_models_by_provider["openai"],
        ["gpt-6-astra"]
    );
    assert_eq!(
        config.selected_models_by_provider["openai"],
        ["gpt-5.6-sol", "future-official-model"]
    );

    apply_official_model_selection(
        &mut config,
        "openai",
        &available,
        &["gpt-6-astra".into(), "gpt-5.6-sol".into()],
        Some(&known),
    )
    .unwrap();

    assert!(config.excluded_official_models_by_provider["openai"].is_empty());
    assert_eq!(config.selected_models_by_provider["openai"], available);
}

#[test]
fn old_official_selection_request_does_not_exclude_new_catalog_models() {
    let mut config = CodeyConfig::default();
    let available = vec![
        "gpt-6-astra".into(),
        "gpt-5.6-sol".into(),
        "future-official-model".into(),
    ];

    apply_official_model_selection(
        &mut config,
        "openai",
        &available,
        &["gpt-5.6-sol".into()],
        None,
    )
    .unwrap();

    assert_eq!(
        config.selected_models_by_provider["openai"],
        ["gpt-6-astra", "gpt-5.6-sol", "future-official-model"]
    );
    assert!(
        !config.excluded_official_models_by_provider["openai"]
            .iter()
            .any(|model| model == "gpt-6-astra" || model == "future-official-model")
    );
}

#[test]
fn native_renderer_preserves_only_the_default_official_catalog() {
    let mut config = CodeyConfig::default();
    config
        .excluded_official_models_by_provider
        .insert("openai".into(), vec!["gpt-6-astra".into()]);

    let mut official = json!({});
    apply_native_catalog_policy(&mut official, &config, "openai", true, false);
    assert_eq!(official["preserve_native_models"], true);
    assert_eq!(official["excluded_native_models"], json!(["gpt-6-astra"]));

    let mut api_key = json!({});
    apply_native_catalog_policy(&mut api_key, &config, "relay", false, false);
    assert!(api_key.get("preserve_native_models").is_none());
    assert!(api_key.get("excluded_native_models").is_none());

    let mut user_catalog = json!({});
    apply_native_catalog_policy(&mut user_catalog, &config, "openai", true, true);
    assert!(user_catalog.get("preserve_native_models").is_none());
    assert!(user_catalog.get("excluded_native_models").is_none());
}

#[test]
fn disabled_native_provider_clears_models_without_preservation() {
    let mut profile = ProviderProfile::new("OpenAI");
    profile.id = "openai".into();
    profile.source_provider_id = Some("openai".into());
    profile.enabled = false;
    let config = CodeyConfig {
        profiles: vec![profile],
        ..CodeyConfig::default()
    };
    let mut catalog = json!({});

    apply_native_catalog_policy(&mut catalog, &config, "openai", true, false);

    assert_eq!(catalog["clear_models"], true);
    assert!(catalog.get("preserve_native_models").is_none());
    assert!(catalog.get("excluded_native_models").is_none());
}

#[test]
fn native_renderer_catalog_and_hot_reload_do_not_require_local_routes() {
    let home = tempfile::tempdir().unwrap();
    let config = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    };
    let model_state = model_catalog::ModelSelectionState {
        third_party_models: vec!["org/model-a".into()],
        upstream_models: vec!["org/model-a".into(), "unchecked-model".into()],
        default_model: "org/model-a".into(),
        ..Default::default()
    };
    let catalog = renderer_model_catalog_value_at(&config, &model_state, home.path());
    assert_eq!(catalog["models"], json!(["org/model-a"]));
    assert!(catalog["model_metadata"][0].get("provider_id").is_none());
    assert!(runtime_supports_current_routes_for_hot_reload(
        &config, &config
    ));
    let enabled = CodeyConfig {
        local_router_enabled: true,
        ..config.clone()
    };
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &enabled, &config
    ));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &config, &enabled
    ));
}

#[test]
fn default_config_exposes_a_native_renderer_catalog() {
    let home = tempfile::tempdir().unwrap();
    let catalog = renderer_model_catalog_value_at(
        &CodeyConfig::default(),
        &model_catalog::ModelSelectionState {
            third_party_models: vec!["org/model-a".into()],
            default_model: "org/model-a".into(),
            ..Default::default()
        },
        home.path(),
    );
    assert_eq!(catalog["native_selection_only"], json!(true));
    assert_eq!(catalog["models"], json!(["org/model-a"]));
    assert!(catalog["model_metadata"][0].get("provider_id").is_none());
}

#[test]
fn native_third_party_gpt_selection_keeps_raw_ids_and_does_not_restore_unchecked_models() {
    let home = tempfile::tempdir().unwrap();
    let provider = codex_provider::CurrentProvider {
        id: "external-provider".into(),
        name: "Native provider".into(),
        official: false,
        supports_remote_compaction: false,
        base_url: "https://example.invalid/v1".into(),
        ..Default::default()
    };
    let mut config = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    }
    .normalize();
    config.upstream_models_by_provider.insert(
        provider.id.clone(),
        vec!["gpt-5.5".into(), "claude-sonnet-4-5".into()],
    );
    let selected = config_with_native_selected_models(
        &config,
        &provider,
        &[],
        &[],
        &["gpt-5.5".into()],
        &[],
        &[],
    )
    .unwrap();
    let state = native_model_state_for_provider(&selected, &provider, home.path()).unwrap();
    assert_eq!(selected.profiles, config.profiles);
    assert_eq!(
        selected.selected_models_by_provider[&provider.id],
        ["gpt-5.5"]
    );
    assert_eq!(state.third_party_models, ["gpt-5.5"]);
    assert_eq!(state.upstream_models, ["gpt-5.5", "claude-sonnet-4-5"]);
    assert!(state.official_models.is_empty());
}

#[test]
fn native_model_conversion_uses_synced_upstream_models_without_enabled_targets() {
    let route = configured_route("route-a", None);
    let config = CodeyConfig {
        local_router_enabled: false,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        upstream_models_by_provider: BTreeMap::from([(
            "route-a".into(),
            vec!["vendor/model".into()],
        )]),
        ..CodeyConfig::default()
    };

    assert_eq!(
        native_upstream_model(&config, "route-a/vendor/model"),
        "vendor/model"
    );
}

#[test]
fn deleted_route_aliases_survive_native_catalog_and_model_conversion() {
    let home = tempfile::tempdir().unwrap();
    let config = CodeyConfig {
        local_router_enabled: false,
        model_alias_history: BTreeMap::from([(
            "deleted/vendor/model".into(),
            "vendor/model".into(),
        )]),
        selected_models_by_provider: BTreeMap::from([(
            "native".into(),
            vec!["codey/raw-model".into()],
        )]),
        ..CodeyConfig::default()
    };
    for (input, expected) in [
        ("deleted/vendor/model", "vendor/model"),
        ("CODEY/vendor/model", "CODEY/vendor/model"),
        ("codey/raw-model", "codey/raw-model"),
        ("vendor/model", "vendor/model"),
        ("unknown/vendor/model", "unknown/vendor/model"),
    ] {
        assert_eq!(native_upstream_model(&config, input), expected);
    }
    let catalog = renderer_model_catalog_value_at(
        &config,
        &model_catalog::ModelSelectionState::default(),
        home.path(),
    );
    assert_eq!(
        catalog["legacy_model_aliases"]["deleted/vendor/model"],
        "vendor/model"
    );
}

#[test]
fn route_mutations_reject_a_stale_settings_revision() {
    let config = CodeyConfig {
        settings_revision: 9,
        ..CodeyConfig::default()
    };

    assert!(ensure_route_revision(&config, 9).is_ok());
    assert!(
        ensure_route_revision(&config, 8)
            .unwrap_err()
            .contains("重新载入")
    );
}

#[test]
fn syncing_one_route_does_not_change_another_routes_models() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    config
        .upstream_models_by_provider
        .insert("route-a".into(), vec!["route-a-model".into()]);
    config
        .selected_models_by_provider
        .insert("route-a".into(), vec!["route-a-model".into()]);
    config
        .selected_models_by_provider
        .insert("route-b".into(), vec!["route-b-manual".into()]);

    let synced = config_with_provider_model_sync(
        &config,
        "route-b",
        vec!["route-b-upstream".into()],
        home.path(),
    );

    assert_eq!(
        synced.upstream_models_by_provider["route-a"],
        ["route-a-model"]
    );
    assert_eq!(
        synced.selected_models_by_provider["route-a"],
        ["route-a-model"]
    );
    assert_eq!(
        synced.upstream_models_by_provider["route-b"],
        ["route-b-upstream", "route-b-manual"]
    );
}

#[test]
fn requested_model_lists_enforce_count_and_id_limits() {
    let too_many = (0..=provider_models::MAX_PROVIDER_MODELS)
        .map(|index| format!("model-{index}"))
        .collect::<Vec<_>>();
    assert!(
        validate_requested_model_list_bounds("其他模型", &too_many)
            .unwrap_err()
            .contains("数量超过安全上限")
    );

    let too_long = vec!["m".repeat(provider_models::MAX_PROVIDER_MODEL_ID_BYTES + 1)];
    assert!(
        validate_requested_model_list_bounds("其他模型", &too_long)
            .unwrap_err()
            .contains("ID 超过安全上限")
    );
}

#[test]
fn manual_model_selection_keeps_first_case_insensitive_duplicate() {
    let official = model_catalog::default_official_model_slugs();
    let (_, selected) = validate_manual_model_selection(
        &official,
        &[],
        &[
            "provider-a".into(),
            "provider-a".into(),
            "Provider-A".into(),
            "provider-b".into(),
        ],
    )
    .unwrap();

    assert_eq!(selected, ["provider-a", "provider-b"]);
}

#[test]
fn model_changes_accept_only_the_known_builtin_catalog_fallback() {
    let home = tempfile::tempdir().unwrap();
    let models = vec!["provider-model".to_string()];
    let missing_cache =
        model_catalog::refresh_for_provider(home.path(), false, Some(&models), &models)
            .unwrap_err();

    assert!(model_catalog_fallback(Err(missing_cache), home.path(), &[], &[]).unwrap());
    assert!(!model_catalog_fallback(Ok(()), home.path(), &[], &[]).unwrap());
    assert_eq!(
        model_catalog_fallback(
            Err(anyhow::anyhow!("模型目录写入失败")),
            home.path(),
            &[],
            &[],
        )
        .unwrap_err(),
        "模型目录写入失败"
    );
}

#[test]
fn synced_models_are_not_marked_as_manual_sources() {
    let official = model_catalog::default_official_model_slugs();

    let manual = validate_manual_third_party_model_sources(
        &official,
        &["provider-synced".into(), "provider-manual".into()],
        &["provider-synced".into()],
        &[],
        &["provider-synced".into(), "provider-manual".into()],
    )
    .unwrap();

    assert_eq!(manual, ["provider-manual"]);
}

#[test]
fn deleted_model_must_be_a_saved_manual_source() {
    let deleted = ["provider-synced".to_string()]
        .into_iter()
        .collect::<HashSet<_>>();

    let error =
        validate_deleted_models_are_manual(&["provider-manual".into()], &deleted).unwrap_err();

    assert!(error.contains("不是手动添加的其他模型"));
}

#[test]
fn provider_sync_reclassifies_old_selected_models_by_the_raw_upstream_list() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    let provider_id = config.current_provider_id().unwrap().to_string();
    config.selected_models_by_provider.insert(
        provider_id.clone(),
        vec!["provider-synced".into(), "provider-manual".into()],
    );

    let synced = config_with_current_provider_model_sync(
        &config,
        vec!["provider-synced".into()],
        true,
        home.path(),
    );

    assert_eq!(
        synced.manual_third_party_models_by_provider[&provider_id],
        ["provider-manual"]
    );
    assert_eq!(
        synced.upstream_models_by_provider[&provider_id],
        ["provider-synced", "provider-manual"]
    );
}

#[test]
fn initial_model_order_is_persisted_without_sync_and_keeps_provider_ownership() {
    let home = tempfile::tempdir().unwrap();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig::default();
    config.attach_current_provider_snapshot(snapshot.clone());
    config
        .selected_models_by_provider
        .insert(key.clone(), vec!["gpt-old".into(), "gpt-new".into()]);
    config.selected_models_by_provider.insert(
        "another-provider".into(),
        vec!["gpt-old".into(), "gpt-new".into()],
    );
    let order = vec!["gpt-new".into(), "gpt-old".into()];
    crate::model_order::apply_provider_order(&mut config, &key, &[]);
    assert_eq!(
        config.selected_models_by_provider[&key],
        ["gpt-old", "gpt-new"]
    );
    crate::model_order::apply_provider_order(&mut config, &key, &order);
    assert_eq!(
        config.selected_models_by_provider["another-provider"],
        ["gpt-old", "gpt-new"]
    );
    let mut persisted: CodeyConfig =
        serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
    persisted.attach_current_provider_snapshot(snapshot);
    let provider = codex_provider::CurrentProvider {
        id: "relay".into(),
        name: "relay".into(),
        official: false,
        supports_remote_compaction: false,
        base_url: "https://relay.example/v1".into(),
        ..Default::default()
    };
    let state = native_model_state_for_provider(&persisted, &provider, home.path()).unwrap();
    assert_eq!(state.third_party_models, ["gpt-new", "gpt-old"]);
    persisted
        .model_order_mode_by_provider
        .insert(key.clone(), crate::model_order::ModelOrderMode::Manual);
    crate::model_order::apply_provider_order(
        &mut persisted,
        &key,
        &["gpt-old".into(), "gpt-new".into()],
    );
    assert_eq!(
        persisted.selected_models_by_provider[&key],
        ["gpt-new", "gpt-old"]
    );
}

#[test]
fn current_provider_sync_defaults_to_official_priority_and_preserves_manual_order() {
    use crate::model_order::ModelOrderMode;
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("models_cache.json"),
        serde_json::to_vec(&json!({"models": [
            {"slug":"gpt-old", "visibility":"list", "priority": 9},
            {"slug":"gpt-new", "visibility":"list", "priority": 1},
            {"slug":"gpt-tied", "visibility":"list", "priority": 1},
            {"slug":"gpt-unranked", "visibility":"list"}
        ]}))
        .unwrap(),
    )
    .unwrap();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig::default();
    config.attach_current_provider_snapshot(snapshot);
    let original: Vec<String> = [
        "custom-b",
        "custom-a",
        "gpt-old",
        "relay/gpt-new",
        "gpt-tied",
        "gpt-unranked",
    ]
    .map(String::from)
    .to_vec();
    config
        .selected_models_by_provider
        .insert(key.clone(), original.clone());
    for mode in [
        None,
        Some(ModelOrderMode::Manual),
        Some(ModelOrderMode::Official),
    ] {
        if let Some(mode) = mode {
            config
                .model_order_mode_by_provider
                .insert(key.clone(), mode);
        }
        let mut persisted: CodeyConfig =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        persisted
            .attach_current_provider_snapshot(config.current_provider_snapshot.clone().unwrap());
        let synced = config_with_current_provider_model_sync(
            &persisted,
            [
                "custom-a",
                "custom-b",
                "gpt-old",
                "relay/gpt-new",
                "gpt-tied",
                "gpt-unranked",
            ]
            .map(String::from)
            .to_vec(),
            true,
            home.path(),
        );
        let expected = if mode != Some(ModelOrderMode::Manual) {
            vec![
                "relay/gpt-new",
                "gpt-tied",
                "gpt-old",
                "gpt-unranked",
                "custom-a",
                "custom-b",
            ]
        } else {
            original.iter().map(String::as_str).collect()
        };
        assert_eq!(synced.selected_models_by_provider[&key], expected);
        assert_eq!(synced.model_order_mode_by_provider.get(&key).copied(), mode);
    }
}

#[test]
fn current_provider_sync_writes_the_fingerprint_key_and_keeps_manual_models() {
    let home = tempfile::tempdir().unwrap();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let list_key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig::default();
    config.attach_current_provider_snapshot(snapshot);
    config.selected_models_by_provider.insert(
        list_key.clone(),
        vec!["provider-synced".into(), "provider-manual".into()],
    );

    let synced = config_with_current_provider_model_sync(
        &config,
        vec!["provider-synced".into()],
        true,
        home.path(),
    );

    assert_eq!(
        synced.manual_third_party_models_by_provider[&list_key],
        ["provider-manual"]
    );
    assert_eq!(
        synced.upstream_models_by_provider[&list_key],
        ["provider-synced", "provider-manual"]
    );
    assert!(!synced.upstream_models_by_provider.contains_key("relay"));
}

#[test]
fn empty_current_provider_sync_does_not_overwrite_the_saved_list() {
    let saved = ["saved-model".to_string()];
    let (models, synced) = startup_model_sync_models_or_fallback(Vec::new(), Some(&saved));

    assert_eq!(models, saved);
    assert!(!synced);
}

#[test]
fn current_provider_sync_does_not_rewrite_a_saved_default_missing_from_the_new_list() {
    let home = tempfile::tempdir().unwrap();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let list_key = snapshot.ownership_key.clone();
    let mut profile = ProviderProfile::new("Relay");
    profile.id = "relay-route".into();
    profile.source_provider_id = Some("relay".into());
    profile.base_url = "https://relay.example/v1".into();
    profile.api_key = "sk-relay".into();
    profile.api_key_configured = true;
    profile.normalize();
    let mut config = CodeyConfig {
        active_profile_id: profile.id.clone(),
        profiles: vec![profile],
        default_model: "relay/old-model".into(),
        initial_route_import_completed: true,
        ..CodeyConfig::default()
    };
    config.attach_current_provider_snapshot(snapshot);
    config
        .upstream_models_by_provider
        .insert(list_key.clone(), vec!["old-model".into()]);

    let synced = config_with_current_provider_model_sync(
        &config,
        vec!["new-model".into()],
        true,
        home.path(),
    );

    assert_eq!(synced.default_model, "relay/old-model");
    assert_eq!(synced.upstream_models_by_provider[&list_key], ["new-model"]);
}

#[test]
fn current_provider_sync_without_a_matching_profile_bumps_revision_once() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.toml"),
        r#"model_provider = "relay"

[model_providers.relay]
name = "Relay"
base_url = "https://relay.example/v1"
wire_api = "responses"
experimental_bearer_token = "fresh-key"
"#,
    )
    .unwrap();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let list_key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig {
        settings_revision: 7,
        default_model: "relay/old-model".into(),
        ..CodeyConfig::default()
    };
    config.attach_current_provider_snapshot(snapshot.clone());

    let synced = apply_fetched_current_provider_models(
        config,
        snapshot,
        vec!["new-model".into()],
        7,
        home.path(),
    )
    .unwrap();

    assert_eq!(synced.settings_revision, 8);
    assert_eq!(synced.upstream_models_by_provider[&list_key], ["new-model"]);
    assert_eq!(synced.default_model, "relay/old-model");
}

#[test]
fn current_provider_default_target_uses_the_fingerprint_list_without_a_profile() {
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let list_key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig {
        default_model: "relay/live-model".into(),
        ..CodeyConfig::default()
    };
    config.attach_current_provider_snapshot(snapshot);
    config
        .selected_models_by_provider
        .insert(list_key, vec!["live-model".into()]);

    let target = model_target_for_current_provider(&config, "live-model").unwrap();

    assert_eq!(target.provider_id, "relay");
    assert_eq!(target.upstream_model, "live-model");
    assert_eq!(target.alias, "relay/live-model");
    assert!(target.route_id.is_empty());
}

#[test]
fn successful_provider_sync_replaces_auto_review_capability() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    let provider_id = config.current_provider_id().unwrap().to_string();

    let supported = config_with_current_provider_model_sync(
        &config,
        vec![
            "provider-model".into(),
            model_id::CODEX_AUTO_REVIEW_MODEL.into(),
        ],
        true,
        home.path(),
    );
    assert!(supported.profiles[0].supports_auto_review);
    assert_eq!(
        supported.upstream_models_by_provider[&provider_id],
        ["provider-model"]
    );

    config = supported;
    let unsupported = config_with_current_provider_model_sync(
        &config,
        vec!["provider-model".into()],
        true,
        home.path(),
    );
    assert!(!unsupported.profiles[0].supports_auto_review);
}

#[test]
fn failed_provider_sync_preserves_auto_review_capability() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    let provider_id = config.current_provider_id().unwrap().to_string();
    config.profiles[0].supports_auto_review = true;
    config
        .upstream_models_by_provider
        .insert(provider_id, vec!["saved-model".into()]);

    let fallback = config_with_current_provider_model_sync(
        &config,
        vec!["saved-model".into()],
        false,
        home.path(),
    );

    assert!(fallback.profiles[0].supports_auto_review);
}

#[test]
fn auto_review_cannot_be_saved_as_a_regular_model() {
    let error =
        validate_regular_route_model_list("其他模型", &[model_id::CODEX_AUTO_REVIEW_MODEL.into()])
            .unwrap_err();

    assert!(error.contains("Auto Review 线路能力开关"));
}

#[test]
fn provider_sync_preserves_only_user_declared_official_models() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig::default();
    let provider_id = config.current_provider_id().unwrap().to_string();
    config.upstream_models_by_provider.insert(
        provider_id.clone(),
        vec!["gpt-5.6-sol".into(), "gpt-5.6-luna".into()],
    );
    config
        .declared_official_models_by_provider
        .insert(provider_id.clone(), vec![" GPT-5.6-SOL ".into()]);

    let synced = config_with_current_provider_model_sync(
        &config,
        vec!["provider-custom-model".into()],
        true,
        home.path(),
    );

    assert_eq!(
        synced.upstream_models_by_provider[&provider_id],
        ["provider-custom-model", "gpt-5.6-sol"]
    );
}

#[test]
fn provider_model_refresh_preserves_subagent_settings_when_no_replacement_is_selected() {
    let home = tempfile::tempdir().unwrap();
    let mut config = CodeyConfig {
        subagent_optimization: true,
        subagent_model: "gpt-5.6-sol".into(),
        subagent_reasoning_effort: "high".into(),
        subagent_roles: crate::config::uniform_subagent_roles("gpt-5.6-sol", "high"),
        ..CodeyConfig::default()
    };
    let provider_id = config.current_provider_id().unwrap().to_string();
    config
        .upstream_models_by_provider
        .insert(provider_id, vec!["gpt-5.6-sol".into()]);

    let synced = config_with_current_provider_model_sync(
        &config,
        vec!["provider-custom-model".into()],
        true,
        home.path(),
    );

    assert!(synced.subagent_optimization);
    assert_eq!(synced.subagent_model, "gpt-5.6-sol");
    assert_eq!(synced.subagent_reasoning_effort, "high");
}

#[tokio::test]
async fn startup_model_sync_does_not_publish_memory_when_persistence_fails() {
    let directory = tempfile::tempdir().unwrap();
    let latest = CodeyConfig::default();
    let mut next = latest.clone();
    let provider_id = next.current_provider_id().unwrap().to_string();
    next.upstream_models_by_provider
        .insert(provider_id, vec!["provider-new".into()]);
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(directory.path()),
        config: tokio::sync::RwLock::new(latest.clone()),
        ..AppState::default()
    });

    let committed = commit_startup_model_sync(&state, latest.clone(), next, true).await;

    assert_eq!(committed, latest);
    assert_eq!(*state.config.read().await, latest);
}

#[tokio::test]
async fn startup_model_sync_persists_models_without_local_router() {
    let directory = tempfile::tempdir().unwrap();
    let latest = CodeyConfig {
        local_router_enabled: false,
        ..CodeyConfig::default()
    };
    let mut next = latest.clone();
    let provider_id = next.current_provider_id().unwrap().to_string();
    next.upstream_models_by_provider
        .insert(provider_id.clone(), vec!["persisted-model".into()]);
    let state = Arc::new(AppState {
        store: crate::config::ConfigStore::new(directory.path().join("config.json")),
        config: tokio::sync::RwLock::new(latest.clone()),
        ..AppState::default()
    });

    let committed = commit_startup_model_sync(&state, latest, next.clone(), true).await;

    assert_eq!(committed, next);
    assert_eq!(*state.config.read().await, next);
    let reloaded = state.store.load().unwrap();
    assert_eq!(
        reloaded.upstream_models_by_provider.get(&provider_id),
        Some(&vec!["persisted-model".to_string()])
    );
}

#[test]
fn has_saved_third_party_model_list_checks_provider_and_saved_models() {
    let official_snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "openai",
        "https://chatgpt.com/backend-api/codex",
        "responses",
        true,
    );
    let mut official = CodeyConfig::default();
    official.attach_current_provider_snapshot(official_snapshot.clone());
    official.upstream_models_by_provider.insert(
        official_snapshot.ownership_key.clone(),
        vec!["gpt-6".into()],
    );
    official
        .selected_models_by_provider
        .insert(official_snapshot.ownership_key, vec!["gpt-6".into()]);
    assert!(!has_saved_third_party_model_list(&official));

    let relay_snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let key = relay_snapshot.ownership_key.clone();
    let mut empty_third_party = CodeyConfig::default();
    empty_third_party.attach_current_provider_snapshot(relay_snapshot.clone());
    assert!(!has_saved_third_party_model_list(&empty_third_party));
    empty_third_party
        .upstream_models_by_provider
        .insert(key.clone(), Vec::new());
    assert!(!has_saved_third_party_model_list(&empty_third_party));

    let mut upstream_only = CodeyConfig::default();
    upstream_only.attach_current_provider_snapshot(relay_snapshot.clone());
    upstream_only
        .upstream_models_by_provider
        .insert(key.clone(), vec!["model-a".into()]);
    assert!(has_saved_third_party_model_list(&upstream_only));

    let mut selected_only = CodeyConfig::default();
    selected_only.attach_current_provider_snapshot(relay_snapshot);
    selected_only
        .selected_models_by_provider
        .insert(key, vec!["model-b".into()]);
    assert!(has_saved_third_party_model_list(&selected_only));
}

#[test]
fn startup_fallback_persists_only_reconciled_subagent_defaults() {
    let mut persisted = CodeyConfig {
        subagent_optimization: true,
        subagent_model: "gpt-5.6-luna".into(),
        subagent_reasoning_effort: "high".into(),
        subagent_roles: crate::config::uniform_subagent_roles("gpt-5.6-luna", "high"),
        ..CodeyConfig::default()
    };
    let provider_id = persisted.current_provider_id().unwrap().to_string();
    persisted
        .upstream_models_by_provider
        .insert(provider_id.clone(), vec!["saved-model".into()]);

    let mut runtime_fallback = persisted.clone();
    runtime_fallback
        .upstream_models_by_provider
        .insert(provider_id.clone(), vec!["fallback-model".into()]);
    runtime_fallback.subagent_model = crate::config::DEFAULT_SUBAGENT_MODEL.into();
    runtime_fallback.subagent_roles.insert(
        crate::config::SUBAGENT_ROLE_DEFAULT.into(),
        crate::config::SubagentRoleConfig::new(crate::config::DEFAULT_SUBAGENT_MODEL, "high"),
    );

    let next = config_with_reconciled_subagent_defaults(&persisted, &runtime_fallback);

    assert_eq!(
        next.upstream_models_by_provider.get(&provider_id),
        Some(&vec!["saved-model".into()])
    );
    assert_eq!(next.subagent_model, crate::config::DEFAULT_SUBAGENT_MODEL);
    assert_eq!(next.subagent_reasoning_effort, "high");
}

#[test]
fn renderer_catalog_routes_every_model_through_the_codey_router_carrier() {
    let mut official = ProviderProfile::new("官方线路");
    official.id = "official-profile".into();
    official.source_provider_id = Some("openai".into());
    official.auth_mode = crate::config::AUTH_MODE_OFFICIAL_ACCOUNT.into();
    official.normalize();

    let mut relay = ProviderProfile::new("中转线路");
    relay.id = "relay".into();
    relay.base_url = "https://relay.example/v1".into();
    relay.api_key = "relay-key".into();
    relay.normalize();

    let mut config = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: official.id.clone(),
        profiles: vec![official, relay],
        official_account_available_this_launch: true,
        ..CodeyConfig::default()
    };
    config
        .selected_models_by_provider
        .insert("relay".into(), vec!["gpt-5.6-sol".into()]);
    config.default_model = "relay/gpt-5.6-sol".into();
    config = config.normalize();

    let model_state = model_catalog::ModelSelectionState {
        official_models: vec![model_catalog::OfficialModelAvailability {
            slug: "gpt-5.6-sol".into(),
            display_name: "GPT-5.6 Sol".into(),
            supported: true,
            supported_reasoning_efforts: vec!["medium".into()],
            default_reasoning_effort: "medium".into(),
        }],
        official_model_ids: vec!["gpt-5.6-sol".into()],
        official_model_order: Vec::new(),
        third_party_models: Vec::new(),
        third_party_model_metadata: Vec::new(),
        manual_third_party_models: Vec::new(),
        upstream_models: Vec::new(),
        default_model: "gpt-5.6-sol".into(),
    };

    let catalog = renderer_model_catalog_value(&config, &model_state);
    let model_names = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(model_names.contains(&"gpt-5.6-sol"));
    assert!(model_names.contains(&"relay/gpt-5.6-sol"));
    assert_eq!(catalog["default_model"].as_str(), Some("relay/gpt-5.6-sol"));
    assert_eq!(
        catalog["model_provider"].as_str(),
        Some(crate::codey_router_session_migrate::ROUTER_PROVIDER_ID)
    );
    assert_eq!(catalog["provider_name"].as_str(), Some("中转线路"));

    let official_metadata = catalog["model_metadata"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["model"].as_str() == Some("gpt-5.6-sol"))
        .unwrap();
    assert_eq!(
        official_metadata["display_name"].as_str(),
        Some("[官] gpt-5.6-sol")
    );
    assert_eq!(official_metadata["route_name"].as_str(), Some("官方线路"));
    assert_eq!(official_metadata["route_prefix"].as_str(), Some("官"));
    assert_eq!(
        official_metadata["provider_id"].as_str(),
        Some(crate::codey_router_session_migrate::ROUTER_PROVIDER_ID)
    );
    assert_eq!(
        official_metadata["source_model"].as_str(),
        Some("gpt-5.6-sol")
    );
    assert_eq!(
        official_metadata["route_provider_id"].as_str(),
        Some("openai")
    );
    assert_eq!(official_metadata["official_account"], true);
    assert_eq!(
        official_metadata["upstream_model"].as_str(),
        Some("gpt-5.6-sol")
    );
    let relay_metadata = catalog["model_metadata"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["model"].as_str() == Some("relay/gpt-5.6-sol"))
        .unwrap();
    assert_eq!(relay_metadata["official_account"], false);
}

#[test]
fn renderer_catalog_keeps_multi_segment_models_from_a_non_current_route() {
    let active = configured_route("active-route", Some("active-model"));
    let mut tokenrouter = configured_route("tokenrouter", Some("z-ai/glm-5.3-free"));
    tokenrouter.name = "TokenRouter".into();
    tokenrouter.short_name = "tokenrouter".into();

    let config = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: active.id.clone(),
        profiles: vec![active, tokenrouter],
        selected_models_by_provider: BTreeMap::from([
            ("active-route".into(), vec!["active-model".into()]),
            ("tokenrouter".into(), vec!["z-ai/glm-5.3-free".into()]),
        ]),
        upstream_models_by_provider: BTreeMap::from([
            ("active-route".into(), vec!["active-model".into()]),
            ("tokenrouter".into(), vec!["z-ai/glm-5.3-free".into()]),
        ]),
        ..CodeyConfig::default()
    }
    .normalize();
    let active_model_state = model_catalog::ModelSelectionState {
        third_party_models: vec!["active-model".into()],
        upstream_models: vec!["active-model".into()],
        default_model: "active-model".into(),
        ..Default::default()
    };

    let catalog = renderer_model_catalog_value(&config, &active_model_state);
    assert!(
        catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model.as_str() == Some("tokenrouter/z-ai/glm-5.3-free"))
    );
    let tokenrouter_metadata = catalog["model_metadata"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["model"].as_str() == Some("tokenrouter/z-ai/glm-5.3-free"))
        .unwrap();
    assert_eq!(
        tokenrouter_metadata["source_model"].as_str(),
        Some("z-ai/glm-5.3-free")
    );
    assert_eq!(
        tokenrouter_metadata["route_provider_id"].as_str(),
        Some("tokenrouter")
    );
}

#[test]
fn provider_route_restart_detection_ignores_model_only_changes() {
    let mut route_a = crate::config::ProviderProfile::new("Route A");
    route_a.id = "route-a".into();
    route_a.base_url = "https://route-a.example/v1".into();
    route_a.api_key = "route-a-secret".into();
    let mut route_b = crate::config::ProviderProfile::new("Route B");
    route_b.id = "route-b".into();
    route_b.base_url = "https://route-b.example/v1".into();
    route_b.api_key = "route-b-secret".into();
    let applied = CodeyConfig {
        active_profile_id: "route-a".into(),
        profiles: vec![route_a, route_b],
        ..CodeyConfig::default()
    };
    let mut current = applied.clone();
    current.active_profile_id = "route-b".into();
    current.profiles[0].name = "Renamed Route A".into();
    current.default_model = "route-b/provider-default".into();
    current
        .selected_models_by_provider
        .insert("route-a".into(), vec!["route-a-model".into()]);

    assert!(!provider_route_requires_restart(&applied, &current));
    assert!(!websocket_transport_requires_restart(&applied, &current));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &applied, &current
    ));
}

#[test]
fn provider_route_restart_detection_catches_route_connection_changes() {
    let mut applied = CodeyConfig::default();
    applied.profiles[0].base_url = "https://route-a.example/v1".into();
    applied.profiles[0].api_key = "route-a-secret".into();
    let mut changed = applied.clone();
    changed.profiles[0].base_url = "https://route-a.example/v2".into();

    assert!(provider_route_requires_restart(&applied, &changed));
}

#[tokio::test]
async fn save_default_model_stores_the_upstream_id_when_the_built_in_router_is_off() {
    let directory = tempfile::tempdir().unwrap();
    let mut profile = ProviderProfile::new("Relay");
    profile.id = "relay-profile".into();
    profile.source_provider_id = Some("relay".into());
    profile.base_url = "https://relay.example/v1".into();
    profile.api_key = "relay-key".into();
    profile.normalize();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let mut config = CodeyConfig {
        local_router_enabled: false,
        active_profile_id: profile.id.clone(),
        profiles: vec![profile],
        default_model: "openai/gpt-6-astra".into(),
        selected_models_by_provider: BTreeMap::from([(
            snapshot.ownership_key.clone(),
            vec!["gpt-5.6-sol".into(), "gpt-6-astra".into()],
        )]),
        upstream_models_by_provider: BTreeMap::from([(
            snapshot.ownership_key.clone(),
            vec!["gpt-5.6-sol".into(), "gpt-6-astra".into()],
        )]),
        ..CodeyConfig::default()
    };
    config.attach_current_provider_snapshot(snapshot);
    let state = std::sync::Arc::new(super::super::AppState {
        store: crate::config::ConfigStore::new(directory.path().join("config.json")),
        config: tokio::sync::RwLock::new(config),
        ..super::super::AppState::default()
    });

    let result = save_default_model(&state, "openai/gpt-6-astra".into(), None)
        .await
        .unwrap();

    assert_eq!(result["status"], "ok");
    assert_eq!(state.config.read().await.default_model, "gpt-6-astra");
}

#[test]
fn built_in_router_hot_reloads_added_and_removed_third_party_routes() {
    let mut route_a = crate::config::ProviderProfile::new("Route A");
    route_a.id = "route-a".into();
    route_a.base_url = "https://route-a.example/v1".into();
    route_a.api_key = "route-a-secret".into();
    let mut route_b = crate::config::ProviderProfile::new("Route B");
    route_b.id = "route-b".into();
    route_b.base_url = "https://route-b.example/v1".into();
    route_b.api_key = "route-b-secret".into();
    let applied = CodeyConfig {
        active_profile_id: "route-a".into(),
        profiles: vec![route_a.clone(), route_b],
        ..CodeyConfig::default()
    };

    let after_delete = CodeyConfig {
        active_profile_id: "route-a".into(),
        profiles: vec![route_a],
        ..applied.clone()
    };
    assert!(provider_route_requires_restart(&applied, &after_delete));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &applied,
        &after_delete
    ));

    let mut route_c = crate::config::ProviderProfile::new("Route C");
    route_c.id = "route-c".into();
    route_c.base_url = "https://route-c.example/v1".into();
    route_c.api_key = "route-c-secret".into();
    let mut after_add = applied.clone();
    after_add.profiles.push(route_c);
    assert!(provider_route_requires_restart(&applied, &after_add));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &applied, &after_add
    ));
}

#[test]
fn websocket_model_changes_hot_reload_with_capabilities_pending_restart() {
    let mut route = crate::config::ProviderProfile::new("WS Route");
    route.id = "route-ws".into();
    route.base_url = "https://route-ws.example/v1".into();
    route.api_key = "route-ws-secret".into();
    route.supports_websockets = true;
    route.normalize();
    let mut applied = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        ..CodeyConfig::default()
    };
    applied
        .selected_models_by_provider
        .insert("route-ws".into(), vec!["model-a".into()]);

    let mut after_add = applied.clone();
    after_add
        .selected_models_by_provider
        .get_mut("route-ws")
        .unwrap()
        .push("model-b".into());
    assert!(websocket_transport_requires_restart(&applied, &after_add));
    assert!(provider_route_requires_restart(&applied, &after_add));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &applied, &after_add
    ));

    let mut after_delete = applied.clone();
    after_delete
        .selected_models_by_provider
        .insert("route-ws".into(), vec!["model-b".into()]);
    assert!(websocket_transport_requires_restart(
        &applied,
        &after_delete
    ));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &applied,
        &after_delete
    ));
}

#[test]
fn websocket_switch_changes_require_restart_and_stop_hot_reload() {
    let mut route = crate::config::ProviderProfile::new("Responses Route");
    route.id = "route-a".into();
    route.base_url = "https://route-a.example/v1".into();
    route.api_key = "route-a-secret".into();
    route.normalize();
    let mut applied = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        ..CodeyConfig::default()
    };
    applied
        .selected_models_by_provider
        .insert("route-a".into(), vec!["model-a".into()]);

    let mut enabled = applied.clone();
    enabled.profiles[0].supports_websockets = true;
    assert!(websocket_transport_requires_restart(&applied, &enabled));
    assert!(provider_route_requires_restart(&applied, &enabled));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &applied, &enabled
    ));

    assert!(websocket_transport_requires_restart(&enabled, &applied));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &enabled, &applied
    ));

    let mut mixed = enabled.clone();
    let mut http_route = crate::config::ProviderProfile::new("HTTP Route");
    http_route.id = "route-http".into();
    http_route.base_url = "https://route-http.example/v1".into();
    http_route.api_key = "route-http-secret".into();
    http_route.normalize();
    mixed.profiles.push(http_route);
    assert!(!websocket_transport_requires_restart(&enabled, &mixed));
    assert!(provider_route_requires_restart(&enabled, &mixed));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &enabled, &mixed
    ));
}

#[test]
fn native_web_search_models_hot_reload_but_capability_switch_requires_restart() {
    let mut route = crate::config::ProviderProfile::new("Search Route");
    route.id = "route-search".into();
    route.base_url = "https://route-search.example/v1".into();
    route.api_key = "route-search-secret".into();
    route.normalize();
    let mut applied = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        ..CodeyConfig::default()
    };
    applied
        .selected_models_by_provider
        .insert("route-search".into(), vec!["model-a".into()]);

    let mut enabled = applied.clone();
    enabled.profiles[0].supports_native_web_search = true;
    assert!(native_web_search_capability_requires_restart(
        &applied, &enabled
    ));
    assert!(provider_route_requires_restart(&applied, &enabled));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &applied, &enabled
    ));

    let mut after_add = enabled.clone();
    after_add
        .selected_models_by_provider
        .get_mut("route-search")
        .unwrap()
        .push("model-b".into());
    assert!(native_web_search_capability_requires_restart(
        &enabled, &after_add
    ));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &enabled, &after_add
    ));
    let mut after_delete = after_add.clone();
    after_delete
        .selected_models_by_provider
        .insert("route-search".into(), vec!["model-b".into()]);
    assert!(runtime_supports_current_routes_for_hot_reload(
        &enabled,
        &after_delete
    ));
}

#[test]
fn native_remote_compaction_snapshot_changes_require_restart_and_stop_hot_reload() {
    let home = tempfile::tempdir().unwrap();
    let read_config = |remote: &str| {
        std::fs::write(home.path().join("config.toml"), format!("model_provider = 'relay'\n[model_providers.relay]\nbase_url = 'https://relay.example/v1'\ncapabilities.remote_compaction = '{remote}'\n")).unwrap();
        let mut config = CodeyConfig::default();
        config.attach_current_provider_snapshot(
            codex_provider::current_provider_snapshot(home.path()).unwrap(),
        );
        config
    };
    let applied = read_config("unsupported");
    let enabled = read_config("v2");
    assert!(remote_compaction_transport_requires_restart(
        &applied, &enabled
    ));
    assert!(remote_compaction_transport_requires_restart(
        &enabled, &applied
    ));
    assert!(provider_route_requires_restart(&applied, &enabled));
    assert!(crate::commands::provider_route_restart_required_for_runtime(&applied, &enabled));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &applied, &enabled
    ));
    assert!(runtime_supports_current_routes_for_hot_reload(
        &enabled, &enabled
    ));
}

#[test]
fn remote_compaction_identity_changes_require_restart_and_stop_hot_reload() {
    let mut route = crate::config::ProviderProfile::new("Responses Route");
    route.id = "route-a".into();
    route.base_url = "https://route-a.example/v1".into();
    route.api_key = "route-a-secret".into();
    route.normalize();
    let applied = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: route.id.clone(),
        profiles: vec![route],
        ..CodeyConfig::default()
    };
    let mut enabled = applied.clone();
    enabled.profiles[0].supports_remote_compaction = true;

    assert!(remote_compaction_transport_requires_restart(
        &applied, &enabled
    ));
    assert!(provider_route_requires_restart(&applied, &enabled));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &applied, &enabled
    ));
    assert!(remote_compaction_transport_requires_restart(
        &enabled, &applied
    ));
}

#[test]
fn official_websocket_transport_is_automatic_and_login_scoped() {
    let mut official = crate::config::ProviderProfile::new("OpenAI 官方直登");
    official.id = crate::config::DERIVED_OFFICIAL_PROFILE_ID.into();
    official.source_provider_id = Some("openai".into());
    official.auth_mode = crate::config::AUTH_MODE_OFFICIAL_ACCOUNT.into();
    official.normalize();

    let mut available = CodeyConfig {
        local_router_enabled: true,
        active_profile_id: official.id.clone(),
        profiles: vec![official],
        official_account_available_this_launch: true,
        ..CodeyConfig::default()
    }
    .normalize();
    available
        .selected_models_by_provider
        .insert("openai".into(), vec!["gpt-5.6-sol".into()]);

    assert!(available.runtime_supports_websockets());
    assert_eq!(
        available.runtime_websocket_model_aliases(),
        vec!["gpt-5.6-sol"]
    );

    let mut unavailable = available.clone();
    unavailable.official_account_available_this_launch = false;
    assert!(!unavailable.runtime_supports_websockets());
    assert!(unavailable.runtime_websocket_model_aliases().is_empty());
    assert!(websocket_transport_requires_restart(
        &available,
        &unavailable
    ));
    assert!(!runtime_supports_current_routes_for_hot_reload(
        &available,
        &unavailable
    ));
}

fn write_models_cache(home: &std::path::Path, order: &[&str]) {
    let models = order
        .iter()
        .enumerate()
        .map(|(index, slug)| json!({"slug": slug, "visibility": "list", "priority": index + 1}))
        .collect::<Vec<_>>();
    std::fs::write(
        home.join("models_cache.json"),
        serde_json::to_vec(&json!({ "models": models })).unwrap(),
    )
    .unwrap();
}

#[test]
fn launch_sync_selects_newly_listed_models_at_their_official_position() {
    use crate::model_order::ModelOrderMode;
    let home = tempfile::tempdir().unwrap();
    write_models_cache(
        home.path(),
        &[
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-terra",
            "gpt-6.1-sol",
        ],
    );
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let key = snapshot.ownership_key.clone();
    let mut config = CodeyConfig::default();
    config.attach_current_provider_snapshot(snapshot);
    config.upstream_models_by_provider.insert(
        key.clone(),
        vec![
            "gpt-6.1-sol".into(),
            "gpt-6.1-terra".into(),
            "relay-unchecked".into(),
        ],
    );
    config.selected_models_by_provider.insert(
        key.clone(),
        vec!["gpt-6.1-sol".into(), "gpt-6.1-terra".into()],
    );
    config
        .model_order_mode_by_provider
        .insert(key.clone(), ModelOrderMode::Manual);

    let synced = config_with_current_provider_model_sync(
        &config,
        [
            "gpt-6.1-sol",
            "gpt-6.1-terra",
            "relay-unchecked",
            "gpt-6.2-astra",
            "gpt-6.2-sol",
        ]
        .map(String::from)
        .to_vec(),
        true,
        home.path(),
    );

    // 手动顺序（6.1-sol 在 6.1-terra 前）保留；未勾选过的 relay-unchecked 不被加回。
    assert_eq!(
        synced.selected_models_by_provider[&key],
        [
            "gpt-6.2-sol",
            "gpt-6.2-astra",
            "gpt-6.1-sol",
            "gpt-6.1-terra"
        ]
    );
}

#[test]
fn manual_sync_selects_newly_listed_models_but_not_on_a_failed_fetch() {
    let home = tempfile::tempdir().unwrap();
    write_models_cache(home.path(), &["gpt-6.2-sol", "gpt-6.1-sol"]);
    let mut config = CodeyConfig::default();
    config
        .upstream_models_by_provider
        .insert("route-a".into(), vec!["gpt-6.1-sol".into()]);
    config
        .selected_models_by_provider
        .insert("route-a".into(), vec!["gpt-6.1-sol".into()]);

    let synced = config_with_provider_model_sync(
        &config,
        "route-a",
        vec!["gpt-6.1-sol".into(), "gpt-6.2-sol".into()],
        home.path(),
    );
    assert_eq!(
        synced.selected_models_by_provider["route-a"],
        ["gpt-6.2-sol", "gpt-6.1-sol"]
    );

    let mut current = config.clone();
    let snapshot = crate::model_ownership::CurrentProviderSnapshot::from_parts(
        "relay",
        "https://relay.example/v1",
        "responses",
        false,
    );
    let key = snapshot.ownership_key.clone();
    current.attach_current_provider_snapshot(snapshot);
    current
        .upstream_models_by_provider
        .insert(key.clone(), vec!["gpt-6.1-sol".into()]);
    current
        .selected_models_by_provider
        .insert(key.clone(), vec!["gpt-6.1-sol".into()]);
    // 启动拉取失败时沿用保存的清单（synced = false），不能把它当作新发现的模型。
    let fallback = config_with_current_provider_model_sync(
        &current,
        vec!["gpt-6.1-sol".into(), "gpt-6.2-sol".into()],
        false,
        home.path(),
    );
    assert_eq!(fallback.selected_models_by_provider[&key], ["gpt-6.1-sol"]);
}
