use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};

use crate::model_catalog_store::{
    derived_catalog_path, load_user_catalog, materialize_derived_catalog,
    migrate_legacy_catalog_if_needed, read_derived_catalog, write_derived_catalog,
};
use crate::model_id;

pub(crate) use crate::model_catalog_store::{
    CatalogSnapshot, is_codey_owned_model_catalog_path, restore_snapshot, snapshot,
};
pub(crate) const THIRD_PARTY_REASONING_EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const THIRD_PARTY_REASONING_EFFORT_ALLOWLIST: [&str; 7] = [
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const GPT_61_SOL_REASONING_EFFORTS: [&str; 6] = ["low", "medium", "high", "xhigh", "max", "ultra"];
pub(crate) const THIRD_PARTY_DEFAULT_REASONING_EFFORT: &str = "low";
const REASONING_LEVEL_DESCRIPTIONS: [(&str, &str); 7] = [
    ("low", "Fast responses with lighter reasoning"),
    (
        "medium",
        "Balances speed and reasoning depth for everyday tasks",
    ),
    ("high", "Greater reasoning depth for complex problems"),
    ("xhigh", "Extra high reasoning depth for complex problems"),
    ("max", "Maximum reasoning depth for the toughest tasks"),
    ("ultra", "Maximum reasoning with automatic task delegation"),
    ("persistent", "Keep working on long-running tasks"),
];
const FAST_SERVICE_TIER_ID: &str = "priority";
const FAST_SPEED_TIER_ID: &str = "fast";
const CONTEXT_1M_WINDOW: u64 = 1_000_000;
const DEFAULT_CONTEXT_WINDOW: u64 = 272_000;
const DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT: u64 = 95;
const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";
/// Official account fallback models, used only when no native catalog is available.
const OFFICIAL_MODELS: [(&str, &str); 7] = [
    ("gpt-6.1-sol", "GPT-6.1-Sol"),
    ("gpt-6-astra", "GPT-6-Astra"),
    ("gpt-6-sol", "GPT-6-Sol"),
    ("gpt-6-luna", "GPT-6-Luna"),
    ("gpt-5.6-sol", "GPT-5.6-Sol"),
    ("gpt-5.6-terra", "GPT-5.6-Terra"),
    ("gpt-5.6-luna", "GPT-5.6-Luna"),
];

#[derive(Debug)]
struct RuntimeModelCacheUnavailable;

#[derive(Debug)]
pub(crate) struct ContextBudgetCatalogError(pub(crate) anyhow::Error);

impl fmt::Display for ContextBudgetCatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{:#}", self.0)
    }
}

impl std::error::Error for ContextBudgetCatalogError {}

impl fmt::Display for RuntimeModelCacheUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(
            "本机 Codex 模型缓存缺少运行时必需字段；请先直接启动官方 Codex 完成模型缓存刷新",
        )
    }
}

impl std::error::Error for RuntimeModelCacheUnavailable {}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfficialModel {
    pub slug: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OfficialModelAvailability {
    pub slug: String,
    pub display_name: String,
    pub supported: bool,
    pub supported_reasoning_efforts: Vec<String>,
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ThirdPartyModelAvailability {
    pub slug: String,
    pub supported_reasoning_efforts: Vec<String>,
    pub default_reasoning_effort: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelectionState {
    pub official_models: Vec<OfficialModelAvailability>,
    pub official_model_ids: Vec<String>,
    pub official_model_order: Vec<String>,
    pub third_party_models: Vec<String>,
    pub third_party_model_metadata: Vec<ThirdPartyModelAvailability>,
    pub manual_third_party_models: Vec<String>,
    pub upstream_models: Vec<String>,
    pub default_model: String,
}

impl ModelSelectionState {
    #[cfg(test)]
    pub fn available_model(&self, requested: &str) -> Option<&str> {
        let requested = requested.trim();
        if requested.is_empty() {
            return None;
        }
        self.official_models
            .iter()
            .find(|model| model.supported && model.slug.eq_ignore_ascii_case(requested))
            .map(|model| model.slug.as_str())
            .or_else(|| {
                self.third_party_models
                    .iter()
                    .find(|model| model.eq_ignore_ascii_case(requested))
                    .map(String::as_str)
            })
    }

    #[cfg(test)]
    pub fn first_available_model(&self) -> Option<&str> {
        self.official_models
            .iter()
            .find(|model| model.supported)
            .map(|model| model.slug.as_str())
            .or_else(|| self.third_party_models.first().map(String::as_str))
    }
}

#[path = "model_catalog/installed_catalog.rs"]
mod installed_catalog;
#[path = "model_catalog/runtime_source.rs"]
mod runtime_source;
pub(crate) use runtime_source::validate_catalog_source;

pub(crate) struct CatalogRefreshArgs<'a> {
    pub codex_app_path: &'a str,
    pub codex_home: &'a Path,
    pub catalog_dir: &'a Path,
    pub official_provider: bool,
    pub include_official_models: bool,
    pub upstream_models: Option<&'a [String]>,
    pub selected_models: &'a [String],
    pub excluded_official_models: &'a [String],
    pub websocket_models: Option<&'a [String]>,
    pub native_web_search_models: Option<&'a [String]>,
    pub context_1m_models: Option<&'a [String]>,
    pub user_catalog: Option<&'a Path>,
}

pub fn default_official_model_slugs() -> Vec<String> {
    OFFICIAL_MODELS
        .iter()
        .map(|(slug, _)| (*slug).to_string())
        .collect()
}

pub(crate) fn legacy_selectable_official_model_slugs() -> Vec<String> {
    [
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-5.5",
        "gpt-5.4",
        "gpt-5.4-mini",
        "gpt-5.3-codex-spark",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

#[cfg(test)]
pub fn refresh_for_provider(
    home: &Path,
    official_provider: bool,
    upstream_models: Option<&[String]>,
    selected_models: &[String],
) -> Result<usize> {
    refresh_catalog(CatalogRefreshArgs {
        codex_app_path: "",
        codex_home: home,
        catalog_dir: home,
        official_provider,
        include_official_models: official_provider,
        upstream_models,
        selected_models,
        excluded_official_models: &[],
        websocket_models: None,
        native_web_search_models: None,
        context_1m_models: None,
        user_catalog: None,
    })
}

pub(crate) fn refresh_catalog(args: CatalogRefreshArgs<'_>) -> Result<usize> {
    refresh_for_provider_with_transport_preferences(args)
}

fn refresh_for_provider_with_transport_preferences(args: CatalogRefreshArgs<'_>) -> Result<usize> {
    let CatalogRefreshArgs {
        codex_app_path,
        codex_home,
        catalog_dir,
        official_provider,
        include_official_models,
        upstream_models,
        selected_models,
        excluded_official_models,
        websocket_models,
        native_web_search_models,
        context_1m_models,
        user_catalog,
    } = args;
    migrate_legacy_catalog_if_needed(codex_home, catalog_dir)?;
    if let Some(user_path) = user_catalog {
        load_user_catalog(user_path)?;
    }
    let official_catalog = match read_official_entries_for_app(
        codex_home,
        catalog_dir,
        user_catalog,
        codex_app_path,
    ) {
        Ok(catalog) => catalog,
        Err(_error) if user_catalog.is_some() => {
            return materialize_user_catalog_without_generated(
                catalog_dir,
                codex_home,
                user_catalog,
                codex_app_path,
            );
        }
        Err(error) => return Err(error),
    };
    let mut official_catalog = official_catalog;
    if user_catalog.is_some() {
        let missing = selected_models
            .iter()
            .filter(|required| {
                !official_catalog.candidates.iter().any(|model| {
                    model["slug"]
                        .as_str()
                        .is_some_and(|slug| model_id::equal(slug, required))
                })
            })
            .collect::<Vec<_>>();
        if !missing.is_empty()
            && let Ok(native) =
                read_official_entries_for_app(codex_home, catalog_dir, None, codex_app_path)
        {
            let mut combined = (*official_catalog).clone();
            for model in &native.candidates {
                if model["slug"].as_str().is_some_and(|slug| {
                    missing
                        .iter()
                        .any(|required| model_id::equal(slug, required))
                }) {
                    combined.candidates.push(model.clone());
                }
            }
            combined.templates.extend(native.templates.iter().cloned());
            official_catalog = Arc::new(combined);
        }
    }
    let official_models = &official_catalog.candidates;
    if user_catalog.is_some() && ensure_runtime_compatible_models(official_models).is_err() {
        return materialize_user_catalog_without_generated(
            catalog_dir,
            codex_home,
            user_catalog,
            codex_app_path,
        );
    }
    let official_slugs = official_models
        .iter()
        .filter_map(|model| model.get("slug").and_then(Value::as_str))
        .map(model_id::key)
        .collect::<HashSet<_>>();
    let excluded_official_keys = excluded_official_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let provider_models_synced = official_provider || upstream_models.is_some();
    let upstream = upstream_models
        .unwrap_or_default()
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let mut catalog_models = official_models
        .iter()
        .filter(|model| {
            let slug = model.get("slug").and_then(Value::as_str);
            if official_provider {
                return slug
                    .is_some_and(|slug| !excluded_official_keys.contains(&model_id::key(slug)));
            }
            if include_official_models {
                return slug
                    .is_some_and(|slug| !excluded_official_keys.contains(&model_id::key(slug)));
            }
            !provider_models_synced
                || slug.is_some_and(|slug| upstream.contains(&model_id::key(slug)))
        })
        .cloned()
        .collect::<Vec<_>>();

    for model in &mut catalog_models {
        let declares_fast_support = declares_fast_speed_support(model);
        ensure_catalog_compatibility(model);
        // Codex 只发送模型目录里声明过的思考强度。目录没有 ultra 时，界面仍能
        // 选中它，请求会被静默改成该模型的默认档（luna 是 medium）。
        ensure_forwarded_ultra_level(model);
        if !official_provider && model["slug"].as_str().is_some_and(is_gpt_61_sol) {
            model["supported_reasoning_levels"] =
                third_party_reasoning_levels("gpt-6.1-sol", model, true);
        }
        expose_supported_model(model);
        if declares_fast_support {
            add_fast_speed_controls(model);
        }
    }

    if !official_provider {
        // Mixed catalogs must keep compatible official raw slugs for spawn_agent,
        // but a newly bundled official model without a local runtime template
        // cannot fail the whole refresh. Official-only generation still
        // fail-closes on that slug.
        catalog_models.retain(model_is_runtime_source_compatible);
        let template = official_models
            .iter()
            .find(|model| {
                model.get("visibility").and_then(Value::as_str) == Some("list")
                    && model_instruction_source(model).is_some()
            })
            .or_else(|| official_models.first())
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!("官方账号模型缓存为空，请先使用官方账号启动一次 Codex")
            })?;
        let mut seen = HashSet::new();
        for (index, model_id) in selected_models.iter().enumerate() {
            let model_id = model_id.trim();
            let model_key = model_id::key(model_id);
            if model_id.is_empty()
                || official_slugs.contains(&model_key)
                || (provider_models_synced && !upstream.contains(&model_key))
                || !seen.insert(model_key)
            {
                continue;
            }
            let source_template =
                official_entry_for_route_model(&official_catalog.templates, model_id);
            let (source_template, preserve_source_runtime_metadata) = source_template
                .map(|source_template| (source_template, true))
                .unwrap_or((&template, false));
            catalog_models.push(synthetic_model(
                source_template,
                model_id,
                index,
                preserve_source_runtime_metadata,
            ));
        }
    }
    if !official_provider {
        crate::model_order::sort_catalog(&mut catalog_models, selected_models);
    }
    if let Some(websocket_models) = websocket_models {
        let websocket_model_keys = websocket_models
            .iter()
            .map(|model| model_id::key(model))
            .collect::<HashSet<_>>();
        for model in &mut catalog_models {
            let prefer_websockets = model
                .get("slug")
                .and_then(Value::as_str)
                .is_some_and(|slug| websocket_model_keys.contains(&model_id::key(slug)));
            model["prefer_websockets"] = json!(prefer_websockets);
        }
    }
    let native_web_search_model_keys = native_web_search_models
        .unwrap_or_default()
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    for model in &mut catalog_models {
        gate_synthetic_native_web_search(model, &native_web_search_model_keys);
    }
    let context_1m_model_keys = context_1m_models
        .unwrap_or_default()
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    for model in &mut catalog_models {
        configure_1m_context_window(model, &context_1m_model_keys);
        if !official_provider
            && (!include_official_models
                || model.get("codey_source").and_then(Value::as_str) == Some("third_party"))
        {
            model["codey_source"] = json!("third_party");
            clear_compaction_identity(model);
        }
    }
    // Validate the selected models so a newly bundled model without a local
    // runtime template cannot block routes that still use older models.
    if !catalog_models.is_empty() {
        ensure_runtime_compatible_models(&catalog_models)?;
    }
    crate::model_catalog_store::materialize_derived_catalog_with_required_models(
        catalog_dir,
        codex_home,
        &catalog_models,
        user_catalog,
        selected_models,
    )?;
    runtime_source::stamp_catalog(catalog_dir, codex_app_path)?;
    let written_models = read_runtime_catalog_models(catalog_dir)?;
    let expected_model_keys = catalog_models
        .iter()
        .filter_map(|model| model.get("slug").and_then(Value::as_str))
        .map(model_id::key)
        .collect::<Vec<_>>();
    let written_model_keys = written_models
        .iter()
        .filter_map(|model| model.get("slug").and_then(Value::as_str))
        .map(model_id::key)
        .collect::<Vec<_>>();
    if user_catalog.is_none() && written_model_keys != expected_model_keys {
        bail!("写入后的 Codey 模型目录与本次生成结果不一致");
    }
    if let Some(user_path) = user_catalog {
        let user_models = load_user_catalog(user_path)?;
        let mut expected_user_keys = user_models
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| model.get("slug").and_then(Value::as_str))
            .map(model_id::key)
            .collect::<Vec<_>>();
        for required in selected_models {
            let key = model_id::key(required);
            if expected_model_keys.contains(&key) && !expected_user_keys.contains(&key) {
                expected_user_keys.push(key);
            }
        }
        if written_model_keys != expected_user_keys {
            bail!("写入后的 Codey 模型目录与用户模型目录不一致");
        }
    }
    Ok(catalog_models.len())
}

fn materialize_user_catalog_without_generated(
    catalog_dir: &Path,
    codex_home: &Path,
    user_catalog: Option<&Path>,
    codex_app_path: &str,
) -> Result<usize> {
    materialize_derived_catalog(catalog_dir, codex_home, &[], user_catalog)?;
    runtime_source::stamp_catalog(catalog_dir, codex_app_path)?;
    Ok(read_runtime_catalog_models(catalog_dir)?.len())
}

#[cfg(test)]
pub fn selection_state(
    home: &Path,
    official_provider: bool,
    upstream_models: Option<&[String]>,
    selected_models: &[String],
    requested_default_model: Option<&str>,
) -> Result<ModelSelectionState> {
    selection_state_with_manual_models(
        home,
        home,
        official_provider,
        upstream_models,
        selected_models,
        &[],
        requested_default_model,
    )
}

#[cfg(test)]
pub fn selection_state_with_manual_models(
    home: &Path,
    catalog_dir: &Path,
    official_provider: bool,
    upstream_models: Option<&[String]>,
    selected_models: &[String],
    manual_third_party_models: &[String],
    requested_default_model: Option<&str>,
) -> Result<ModelSelectionState> {
    selection_state_with_manual_models_and_exclusions(
        home,
        catalog_dir,
        official_provider,
        upstream_models,
        selected_models,
        manual_third_party_models,
        &[],
        requested_default_model,
    )
}

#[allow(clippy::too_many_arguments)]
#[cfg(test)]
pub fn selection_state_with_manual_models_and_exclusions(
    home: &Path,
    catalog_dir: &Path,
    official_provider: bool,
    upstream_models: Option<&[String]>,
    selected_models: &[String],
    manual_third_party_models: &[String],
    excluded_official_models: &[String],
    requested_default_model: Option<&str>,
) -> Result<ModelSelectionState> {
    selection_state_with_catalog_options(
        home,
        catalog_dir,
        official_provider,
        upstream_models,
        selected_models,
        manual_third_party_models,
        excluded_official_models,
        requested_default_model,
        None,
        "",
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn selection_state_with_catalog_options(
    home: &Path,
    catalog_dir: &Path,
    official_provider: bool,
    upstream_models: Option<&[String]>,
    selected_models: &[String],
    manual_third_party_models: &[String],
    excluded_official_models: &[String],
    requested_default_model: Option<&str>,
    user_catalog: Option<&Path>,
    codex_app_path: &str,
) -> Result<ModelSelectionState> {
    // Model provenance comes from the current provider snapshot, not from a
    // slug prefix. An API-key provider may legitimately expose a model whose
    // id also appears in the official catalog; it must stay a third-party
    // catalog entry instead of acquiring official-account semantics.
    let official_catalog =
        match read_official_entries_for_app(home, catalog_dir, user_catalog, codex_app_path) {
            Ok(catalog) => catalog,
            Err(error) if official_provider => return Err(error),
            Err(_) => Arc::new(OfficialCatalogEntries::default()),
        };
    let official_entries = &official_catalog.candidates;
    let official_model_ids = official_entries
        .iter()
        .filter_map(|model| model.get("slug").and_then(Value::as_str))
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    let excluded_official_keys = excluded_official_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let provider_models_synced = official_provider || upstream_models.is_some();
    let upstream_models = upstream_models.unwrap_or_default();
    let upstream = upstream_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let official_models: Vec<OfficialModelAvailability> = if official_provider {
        official_entries
            .iter()
            .filter_map(|model| {
                let slug = model.get("slug").and_then(Value::as_str).unwrap_or("");
                let supported_reasoning_efforts =
                    with_forwarded_ultra(slug, reasoning_efforts_from_value(model));
                let default_reasoning_effort =
                    default_reasoning_effort_from_value(model, &supported_reasoning_efforts);
                let model = official_model_from_value(model)?;
                let supported = !excluded_official_keys.contains(&model_id::key(&model.slug));
                Some(OfficialModelAvailability {
                    slug: model.slug,
                    display_name: model.display_name,
                    supported,
                    supported_reasoning_efforts,
                    default_reasoning_effort,
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let third_party_models = if official_provider {
        Vec::new()
    } else {
        let mut seen = HashSet::new();
        selected_models
            .iter()
            .filter_map(|model| {
                let model = model.trim();
                let key = model_id::key(model);
                if key.is_empty()
                    || (provider_models_synced && !upstream.contains(&key))
                    || !seen.insert(key)
                {
                    return None;
                }
                Some(model.to_string())
            })
            .collect()
    };
    let manual_model_keys = manual_third_party_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let manual_third_party_models = if official_provider {
        Vec::new()
    } else {
        third_party_models
            .iter()
            .filter(|model| manual_model_keys.contains(&model_id::key(model)))
            .cloned()
            .collect()
    };
    let default_model = effective_default_model(
        &official_models,
        &third_party_models,
        requested_default_model,
    );
    let third_party_model_metadata = if official_provider {
        Vec::new()
    } else {
        third_party_model_metadata_from_entries(
            official_entries,
            &official_catalog.templates,
            &third_party_models,
        )
    };
    Ok(ModelSelectionState {
        official_models,
        official_model_ids,
        official_model_order: if user_catalog.is_none() {
            official_catalog.official_order.clone()
        } else {
            official_model_order(home, catalog_dir, codex_app_path)
        },
        third_party_models,
        third_party_model_metadata,
        manual_third_party_models,
        upstream_models: if official_provider {
            Vec::new()
        } else {
            upstream_models.to_vec()
        },
        default_model,
    })
}

fn effective_default_model(
    official_models: &[OfficialModelAvailability],
    third_party_models: &[String],
    requested_default_model: Option<&str>,
) -> String {
    let requested = requested_default_model
        .map(str::trim)
        .filter(|model| !model.is_empty());
    if let Some(requested) = requested {
        if let Some(model) =
            available_requested_model(official_models, third_party_models, requested)
        {
            return model;
        }
        let stripped = model_id::strip_route_alias(requested);
        if stripped != requested
            && let Some(model) =
                available_requested_model(official_models, third_party_models, stripped)
        {
            return model;
        }
    }
    official_models
        .iter()
        .find(|model| model.supported)
        .map(|model| model.slug.clone())
        .or_else(|| third_party_models.first().cloned())
        .unwrap_or_default()
}

fn available_requested_model(
    official_models: &[OfficialModelAvailability],
    third_party_models: &[String],
    requested: &str,
) -> Option<String> {
    official_models
        .iter()
        .find(|model| model.supported && model_id::equal(&model.slug, requested))
        .map(|model| model.slug.clone())
        .or_else(|| {
            third_party_models
                .iter()
                .find(|model| model_id::equal(model, requested))
                .cloned()
        })
}

pub fn is_available(catalog_dir: &Path) -> bool {
    read_derived_catalog(catalog_dir).is_some_and(|value| {
        let models = catalog_models_from_value(&value);
        runtime_compatible_models(&models)
    })
}

/// 用户目录只覆盖明确配置的预算，保留模型指令和其余元数据，也不执行
/// Codey 缓存迁移。每次从原目录生成，恢复默认不会继承旧副本的预算。
#[cfg(test)]
pub(crate) fn render_context_catalog_overlay(
    source: &Path,
    contexts: &BTreeMap<String, crate::config::ModelContextConfig>,
) -> Result<Option<Vec<u8>>> {
    render_context_catalog_overlay_with_required_models(
        source.parent().unwrap(),
        source,
        contexts,
        &[],
    )
}

pub(crate) fn render_context_catalog_overlay_with_required_models(
    home: &Path,
    source: &Path,
    contexts: &BTreeMap<String, crate::config::ModelContextConfig>,
    required_models: &[String],
) -> Result<Option<Vec<u8>>> {
    if contexts.is_empty() && required_models.is_empty() {
        return Ok(None);
    }
    let bytes = fs::read(source)
        .with_context(|| format!("读取自定义模型目录失败：{}", source.display()))?;
    let mut catalog: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析自定义模型目录失败：{}", source.display()))?;
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("自定义模型目录缺少 models 数组：{}", source.display()))?;
    let mut indices = BTreeMap::new();
    for (index, model) in models.iter().enumerate() {
        if let Some(slug) = model.get("slug").and_then(Value::as_str) {
            indices
                .entry(model_id::key(slug))
                .and_modify(|entry| *entry = None)
                .or_insert(Some(index));
        }
    }
    let mut targets = contexts
        .iter()
        .map(|(model, policy)| (model_id::key(model), (model.as_str(), Some(policy))))
        .collect::<BTreeMap<_, _>>();
    for model in required_models {
        targets
            .entry(model_id::key(model))
            .or_insert((model.as_str(), None));
    }
    let mut runtime_models = None;
    let mut supplemented = false;
    for (key, (model, policy)) in targets {
        let kind = if policy.is_some() {
            "预算模型"
        } else {
            "必需模型"
        };
        let target_error = |error: anyhow::Error| -> anyhow::Error {
            if policy.is_some() {
                ContextBudgetCatalogError(error).into()
            } else {
                error
            }
        };
        let missing_model = || {
            anyhow::anyhow!(
                "自定义模型目录缺少已启用的{kind}：{model}（{}）",
                source.display()
            )
        };
        let index = match indices.get(&key) {
            Some(Some(index)) => *index,
            Some(None) => {
                return Err(target_error(anyhow::anyhow!(
                    "自定义模型目录中的{kind}重复：{model}（{}）",
                    source.display()
                )));
            }
            None => {
                let runtime_path = derived_catalog_path(home);
                // 普通运行时读取会去重；补齐前必须保留原数组以检查歧义。
                let fallback = match &runtime_models {
                    Some(models) => models,
                    None => {
                        let models = read_context_fallback_models(&runtime_path)
                            .with_context(missing_model)
                            .map_err(target_error)?;
                        runtime_models.insert(models)
                    }
                };
                let mut matches = fallback.iter().filter(|candidate| {
                    candidate
                        .get("slug")
                        .and_then(Value::as_str)
                        .is_some_and(|slug| model_id::key(slug) == key)
                });
                let candidate = matches
                    .next()
                    .ok_or_else(|| target_error(missing_model()))?;
                if matches.next().is_some() {
                    return Err(target_error(anyhow::anyhow!(
                        "Codey 运行时模型目录中的{kind}重复：{model}（{}）",
                        runtime_path.display()
                    )));
                }
                if !runtime_compatible_models(std::slice::from_ref(candidate)) {
                    return Err(target_error(anyhow::anyhow!(
                        "Codey 运行时模型目录中的{kind}缺少 Codex 必需字段：{model}（{}）",
                        runtime_path.display()
                    )));
                }
                let mut candidate = candidate.clone();
                if policy.is_none()
                    && candidate
                        .get("codey_context_source")
                        .and_then(Value::as_str)
                        == Some("user_declared")
                    && candidate.get("codey_context_base").is_some()
                {
                    // 仅恢复已取消的用户预算，不迁移后备元数据或移除插件预算。
                    configure_1m_context_window(&mut candidate, &HashSet::new());
                }
                let index = models.len();
                models.push(candidate);
                indices.insert(key, Some(index));
                supplemented = true;
                index
            }
        };
        apply_model_context(&mut models[index], policy).map_err(ContextBudgetCatalogError)?;
    }
    if contexts.is_empty() && !supplemented {
        return Ok(None);
    }
    let mut bytes = serde_json::to_vec_pretty(&catalog).context("序列化模型预算副本失败")?;
    bytes.push(b'\n');
    Ok(Some(bytes))
}

fn read_context_fallback_models(path: &Path) -> Result<Vec<Value>> {
    let bytes = fs::read(path)
        .with_context(|| format!("读取 Codey 运行时模型目录失败：{}", path.display()))?;
    let catalog: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析 Codey 运行时模型目录失败：{}", path.display()))?;
    catalog
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Codey 运行时模型目录缺少 models 数组：{}", path.display()))
}

pub(crate) fn prepare_context_catalog_overlay(
    catalog_dir: &Path,
    source: &Path,
    contexts: &BTreeMap<String, crate::config::ModelContextConfig>,
    required_models: &[String],
) -> Result<PathBuf> {
    let Some(bytes) = render_context_catalog_overlay_with_required_models(
        catalog_dir,
        source,
        contexts,
        required_models,
    )?
    else {
        return Ok(source.to_path_buf());
    };
    // 内容变化使用新路径，保存设置或另一个进程启动不会改写运行中的目录。
    let path = catalog_dir
        .join("context-overrides")
        .join(format!("{}.json", crate::fs_util::sha256_hex(&bytes)));
    if !fs::read(&path).is_ok_and(|current| current == bytes) {
        crate::fs_util::atomic_write_private_with_parent(&path, &bytes)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(path)
}

pub(crate) fn apply_catalog_contexts(
    catalog_dir: &Path,
    contexts: &std::collections::BTreeMap<String, crate::config::ModelContextConfig>,
    context_1m_models: &[String],
) -> Result<()> {
    let Some(mut catalog) = read_derived_catalog(catalog_dir) else {
        return Ok(());
    };
    let allowed = context_1m_models
        .iter()
        .map(|model| model_id::key(model))
        .collect();
    {
        let Some(models) = catalog.get_mut("models").and_then(Value::as_array_mut) else {
            return Ok(());
        };
        for model in models {
            configure_1m_context_window(model, &allowed);
            let policy = model.get("slug").and_then(Value::as_str).and_then(|slug| {
                contexts
                    .iter()
                    .find(|(key, _)| model_id::equal(key, slug))
                    .map(|(_, policy)| policy)
            });
            apply_model_context(model, policy)?;
        }
    }
    write_derived_catalog(catalog_dir, &catalog)?;
    Ok(())
}

const CONTEXT_WINDOW_FIELDS: [&str; 5] = [
    "context_window",
    "max_context_window",
    "effective_context_window_percent",
    "auto_compact_token_limit",
    "codey_context_source",
];

fn configure_1m_context_window(model: &mut Value, allowed_model_keys: &HashSet<String>) {
    if model.get("codey_source").and_then(Value::as_str) == Some("third_party")
        && model.get("codey_context_source").is_none()
        && !model
            .get("slug")
            .and_then(Value::as_str)
            .is_some_and(|slug| {
                let upstream = slug.split_once('/').map_or(slug, |(_, model)| model);
                default_official_model_slugs()
                    .iter()
                    .any(|official| model_id::equal(official, upstream))
            })
    {
        model["context_window"] = json!(32_768);
        model["max_context_window"] = json!(32_768);
        model["effective_context_window_percent"] = json!(95);
        model["auto_compact_token_limit"] = Value::Null;
        model["codey_context_source"] = json!("conservative_fallback");
    }
    // Preserve the unmodified declaration so cached catalogs can remove an
    // override without inheriting stale window/threshold values.
    if model.get("codey_context_base").is_none()
        && matches!(
            model.get("codey_context_source").and_then(Value::as_str),
            None | Some("legacy_1m")
        )
        && model.get("context_window").and_then(Value::as_u64) == Some(CONTEXT_1M_WINDOW)
    {
        // Migrate a pre-baseline Codey override once. A source explicitly
        // identified as official metadata must retain its declared window.
        model["context_window"] = json!(DEFAULT_CONTEXT_WINDOW);
        model["max_context_window"] = json!(DEFAULT_CONTEXT_WINDOW);
        model["effective_context_window_percent"] = json!(DEFAULT_EFFECTIVE_CONTEXT_WINDOW_PERCENT);
        model["auto_compact_token_limit"] = Value::Null;
    }
    if let Some(base) = model.get("codey_context_base").cloned() {
        for field in CONTEXT_WINDOW_FIELDS {
            if let Some(value) = base.get(field) {
                model[field] = value.clone();
            } else if let Some(object) = model.as_object_mut() {
                object.remove(field);
            }
        }
    } else {
        let mut base = serde_json::Map::new();
        for field in CONTEXT_WINDOW_FIELDS {
            if let Some(value) = model.get(field) {
                base.insert(field.to_string(), value.clone());
            }
        }
        model["codey_context_base"] = Value::Object(base);
    }
    let allowed = model
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(|slug| allowed_model_keys.contains(&model_id::key(slug)));
    if allowed {
        model["codey_context_source"] = json!("legacy_1m");
        model["context_window"] = json!(CONTEXT_1M_WINDOW);
        model["max_context_window"] = json!(CONTEXT_1M_WINDOW);
        model["effective_context_window_percent"] = json!(100);
        model["auto_compact_token_limit"] = Value::Null;
    }
}

pub(crate) fn context_metadata_for_config(
    catalog_dir: &Path,
    config: &crate::config::CodeyConfig,
) -> std::collections::BTreeMap<String, serde_json::Map<String, Value>> {
    let mut models = read_runtime_catalog_models(catalog_dir).unwrap_or_default();
    let allowed = config
        .runtime_1m_context_model_aliases()
        .iter()
        .map(|id| model_id::key(id))
        .collect();
    let contexts = config.runtime_enabled_model_contexts();
    // 共享目录可能已写入下次启动的预算，显示值按已生效配置重新计算。
    for model in &mut models {
        configure_1m_context_window(model, &allowed);
        let policy = model["slug"].as_str().and_then(|slug| {
            contexts
                .iter()
                .find(|(key, _)| model_id::equal(key, slug))
                .map(|(_, policy)| policy)
        });
        if let Err(error) = apply_model_context(model, policy) {
            eprintln!("计算已生效模型预算失败：{error:#}");
            return BTreeMap::new();
        }
    }
    models
        .into_iter()
        .filter_map(|model| {
            let slug = model["slug"].as_str()?.to_string();
            let fields = [
                "context_window",
                "max_context_window",
                "effective_context_window_percent",
                "auto_compact_token_limit",
                "codey_context_source",
            ];
            Some((
                slug,
                fields
                    .into_iter()
                    .map(|field| (field.to_string(), model[field].clone()))
                    .collect(),
            ))
        })
        .collect()
}

pub(crate) fn apply_model_context(
    model: &mut Value,
    policy: Option<&crate::config::ModelContextConfig>,
) -> Result<()> {
    let Some(policy) = policy else {
        return Ok(());
    };
    policy.validate().map_err(anyhow::Error::msg)?;
    let window = policy.context_window_tokens;
    let percent = (window - policy.reserve_output_tokens.unwrap_or(0)) * 100 / window;
    model["context_window"] = json!(window);
    model["max_context_window"] = json!(window);
    model["effective_context_window_percent"] = json!(percent);
    model["auto_compact_token_limit"] = json!(
        policy
            .auto_compact_token_limit
            .unwrap_or((window * 9 / 10).min(window * percent / 100))
    );
    model["codey_context_source"] = json!("user_declared");
    Ok(())
}

/// Repairs catalogs written by older Codey versions that copied model-cache
/// entries without Codex's now-required `description` fields on models and
/// their reasoning levels.
pub(crate) fn repair_missing_descriptions(codex_home: &Path, catalog_dir: &Path) -> Result<bool> {
    migrate_legacy_catalog_if_needed(codex_home, catalog_dir)?;
    let path = derived_catalog_path(catalog_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("读取待修复的 Codey 模型目录失败：{}", path.display()));
        }
    };
    let mut catalog: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析待修复的 Codey 模型目录失败：{}", path.display()))?;
    let models = catalog
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .ok_or_else(|| anyhow::anyhow!("待修复的 Codey 模型目录缺少 models 数组"))?;
    if !models.iter().any(model_needs_description_repair) {
        return Ok(false);
    }
    let mut repaired = false;
    for model in models.iter_mut() {
        if !model_has_runtime_description(model) {
            let description = model
                .get("display_name")
                .and_then(Value::as_str)
                .or_else(|| model.get("slug").and_then(Value::as_str))
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(ToString::to_string);
            if let Some(description) = description {
                model["description"] = json!(description);
                repaired = true;
            }
        }
        if let Some(levels) = model
            .get_mut("supported_reasoning_levels")
            .and_then(Value::as_array_mut)
        {
            for level in levels {
                if level_has_runtime_description(level) {
                    continue;
                }
                let effort = level.get("effort").and_then(Value::as_str);
                if let Some(effort) = effort {
                    level["description"] = json!(reasoning_level_description(effort));
                    repaired = true;
                }
            }
        }
    }
    if models.iter().any(model_needs_description_repair) {
        bail!("旧版 Codey 模型目录存在无法自动补全 description 的条目");
    }
    debug_assert!(repaired);

    let mut contents =
        serde_json::to_vec_pretty(&catalog).context("序列化已修复的 Codey 模型目录失败")?;
    contents.push(b'\n');
    crate::fs_util::atomic_write_private_with_parent(&path, &contents)?;
    Ok(true)
}

/// Makes a previously generated catalog safe to reuse when the upstream model
/// cache cannot be refreshed. Older catalogs may still advertise native Web
/// Search for a route whose protocol or capability setting has since changed.
/// This fallback is intentionally subtractive: it can remove stale capability
/// metadata, but never invent support that was absent from the cached source.
pub(crate) fn prepare_cached_catalog_for_native_web_search(
    catalog_dir: &Path,
    native_web_search_models: &[String],
    context_1m_models: &[String],
) -> Result<bool> {
    let Some(mut catalog) = read_derived_catalog(catalog_dir) else {
        return Ok(false);
    };
    let mut models = catalog_models_from_value(&catalog);
    if !runtime_compatible_models(&models) {
        return Ok(false);
    }

    let allowed_model_keys = native_web_search_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let context_1m_model_keys = context_1m_models
        .iter()
        .map(|model| model_id::key(model))
        .collect::<HashSet<_>>();
    let mut apply_gates = || {
        let mut changed = false;
        for model in &mut models {
            let compaction_changed =
                model["codey_source"] == "third_party" && clear_compaction_identity(model);
            let search_changed = gate_cached_native_web_search(model, &allowed_model_keys);
            let had_base = model.get("codey_context_base").is_some();
            let previous = CONTEXT_WINDOW_FIELDS.map(|field| model.get(field).cloned());
            configure_1m_context_window(model, &context_1m_model_keys);
            let context_changed = !had_base
                || CONTEXT_WINDOW_FIELDS
                    .into_iter()
                    .zip(&previous)
                    .any(|(field, previous)| model.get(field) != previous.as_ref());
            changed |= compaction_changed || search_changed || context_changed;
        }
        changed
    };
    if !apply_gates() {
        return Ok(true);
    }

    if apply_gates() {
        bail!("复用的 Codey 模型目录仍包含与当前线路不匹配的原生网页搜索能力");
    }
    catalog["models"] = Value::Array(models);
    write_derived_catalog(catalog_dir, &catalog)?;
    Ok(true)
}

pub fn is_runtime_model_cache_unavailable(error: &anyhow::Error) -> bool {
    error.is::<RuntimeModelCacheUnavailable>()
}

/// Signature of the catalog source files, used to reuse a parse across the
/// back-to-back `refresh_for_provider` + `selection_state` calls on every
/// launch and across repeated config-page lookups. The paths are part of the
/// key so entries can never leak between Codex homes.
type CatalogSignature = Vec<(PathBuf, u64, Option<std::time::SystemTime>)>;
#[derive(Clone, Default)]
struct OfficialCatalogEntries {
    candidates: Vec<Value>,
    templates: Vec<Value>,
    official_order: Vec<String>,
}

type OfficialEntriesCache = std::sync::Mutex<
    Option<(
        CatalogSignature,
        Option<runtime_source::RuntimeCatalogSource>,
        std::sync::Arc<OfficialCatalogEntries>,
    )>,
>;

static OFFICIAL_ENTRIES_CACHE: std::sync::OnceLock<OfficialEntriesCache> =
    std::sync::OnceLock::new();

fn catalog_signature(paths: &[PathBuf]) -> CatalogSignature {
    paths
        .iter()
        .map(|path| match fs::metadata(path) {
            Ok(metadata) => (path.clone(), metadata.len(), metadata.modified().ok()),
            Err(_) => (path.clone(), 0, None),
        })
        .collect()
}

fn read_official_entries_for_app(
    codex_home: &Path,
    catalog_dir: &Path,
    user_catalog: Option<&Path>,
    codex_app_path: &str,
) -> Result<std::sync::Arc<OfficialCatalogEntries>> {
    let source = runtime_source::catalog_source_for_app(codex_app_path);
    let mut paths = user_catalog
        .into_iter()
        .map(Path::to_path_buf)
        .collect::<Vec<_>>();
    paths.push(codex_home.join("models_cache.json"));
    paths.push(derived_catalog_path(catalog_dir));
    let signature = catalog_signature(&paths);
    let cache = OFFICIAL_ENTRIES_CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock()
        && let Some((cached_signature, cached_source, entries)) = guard.as_ref()
        && *cached_signature == signature
        && cached_source.as_ref() == source.as_ref().ok()
    {
        // 缓存命中只递增引用计数；下游要么只读、要么本来就会拷贝出自己的
        // 工作副本，无需整目录深拷贝。
        return Ok(std::sync::Arc::clone(entries));
    }
    let rejection = runtime_source::validate_catalog_source_with(catalog_dir, &source).err();
    if let Some(error) = &rejection {
        eprintln!("拒绝模型目录：{error:#}");
        paths.pop();
    }
    let installed = source
        .as_ref()
        .ok()
        .and_then(|source| installed_catalog::installed_catalog(source, catalog_dir));
    let entries =
        read_official_entries_uncached(&paths, user_catalog.is_some(), installed.as_deref());
    let entries = std::sync::Arc::new(match rejection {
        Some(error) => entries.with_context(|| format!("拒绝模型目录：{error:#}"))?,
        None => entries?,
    });
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((signature, source.ok(), std::sync::Arc::clone(&entries)));
    }
    Ok(entries)
}

pub(crate) fn official_model_order(
    home: &Path,
    catalog_dir: &Path,
    codex_app_path: &str,
) -> Vec<String> {
    read_official_entries_for_app(home, catalog_dir, None, codex_app_path)
        .map(|catalog| catalog.official_order.clone())
        .unwrap_or_else(|error| {
            eprintln!("读取官方模型排序失败：{error:#}");
            Vec::new()
        })
}

fn read_official_entries_uncached(
    paths: &[PathBuf],
    complete_candidate_from_fallbacks: bool,
    installed: Option<&installed_catalog::InstalledCatalog>,
) -> Result<OfficialCatalogEntries> {
    let mut file_catalogs = Vec::new();
    let mut native_models = None;
    let mut native_client_version = None;
    let mut bundled_fast_model_slugs = HashSet::new();
    let mut bundled_official_order = Vec::new();
    let mut last_error = None;
    for (index, path) in paths.iter().enumerate() {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let value = match serde_json::from_slice::<Value>(&bytes) {
            Ok(value) => value,
            Err(error) => {
                last_error = Some(error.to_string());
                continue;
            }
        };
        let models = official_models_from_value(&value);
        if index == 0 {
            native_models = Some(models);
            native_client_version = value
                .get("client_version")
                .and_then(Value::as_str)
                .map(str::to_string);
        } else if !models.is_empty() {
            file_catalogs.push(models);
        }
    }
    let mut catalogs = file_catalogs.iter().map(Vec::as_slice).collect::<Vec<_>>();
    // 本机 Codex 的内置目录比随附目录新，排在前面补全模板与 Fast 声明。
    if let Some(installed) = installed {
        bundled_official_order = crate::model_order::official_order(&installed.models);
        bundled_fast_model_slugs.extend(installed.models.iter().filter_map(|model| {
            declares_fast_speed_support(model)
                .then(|| model.get("slug").and_then(Value::as_str))
                .flatten()
                .map(model_id::key)
        }));
        catalogs.push(&installed.models);
    }
    let bundled_models = codey_runtime_core::model_suffix::bundled_model_catalog()
        .map(|value| official_models_from_value(&value))
        .unwrap_or_default();
    if !bundled_models.is_empty() {
        if bundled_official_order.is_empty() {
            bundled_official_order = crate::model_order::official_order(&bundled_models);
        }
        bundled_fast_model_slugs.extend(bundled_models.iter().filter_map(|model| {
            declares_fast_speed_support(model)
                .then(|| model.get("slug").and_then(Value::as_str))
                .flatten()
                .map(model_id::key)
        }));
        catalogs.push(&bundled_models);
    }

    if let Some(native_models) = native_models {
        let native_order = crate::model_order::official_order(&native_models);
        // 用户目录自带顺序；只有 Codex 的服务端缓存需要与本机内置目录比较新旧。
        let official_order = match installed {
            Some(installed) if !complete_candidate_from_fallbacks => {
                installed_catalog::merge_official_order(
                    &native_order,
                    native_client_version.as_deref(),
                    installed,
                )
            }
            _ => native_order,
        };
        let templates = native_models
            .into_iter()
            .map(|mut model| {
                let slug = model
                    .get("slug")
                    .and_then(Value::as_str)
                    .expect("catalog normalization keeps a non-empty slug")
                    .to_string();
                let fallbacks = catalogs
                    .iter()
                    .flat_map(|models| models.iter())
                    .filter(|fallback| {
                        fallback
                            .get("slug")
                            .and_then(Value::as_str)
                            .is_some_and(|candidate| model_id::equal(candidate, &slug))
                    })
                    .collect::<Vec<_>>();
                if complete_candidate_from_fallbacks {
                    for fallback in &fallbacks {
                        fill_missing_model_fields(&mut model, fallback);
                    }
                }
                complete_reasoning_metadata(&mut model, &fallbacks);
                if !declares_fast_speed_support(&model)
                    && bundled_fast_model_slugs.contains(&model_id::key(&slug))
                {
                    add_fast_speed_controls(&mut model);
                }
                if !model_has_runtime_description(&model) {
                    let description = model
                        .get("display_name")
                        .and_then(Value::as_str)
                        .unwrap_or(&slug)
                        .to_string();
                    model["description"] = json!(description);
                }
                Ok(model)
            })
            .collect::<Result<Vec<_>>>()?;
        let candidates = templates
            .iter()
            .filter(|model| {
                complete_candidate_from_fallbacks
                    || model.get("visibility").and_then(Value::as_str) == Some("list")
            })
            .cloned()
            .collect();
        return Ok(OfficialCatalogEntries {
            candidates,
            templates,
            official_order,
        });
    }

    if catalogs.is_empty() {
        bail!(
            "{}",
            last_error.unwrap_or_else(|| "找不到可用的 Codex 模型模板".to_string())
        );
    }

    let templates = fallback_official_templates(&catalogs, &bundled_fast_model_slugs)?;
    Ok(OfficialCatalogEntries {
        candidates: templates.clone(),
        templates,
        official_order: bundled_official_order,
    })
}

fn fallback_official_templates(
    catalogs: &[&[Value]],
    bundled_fast_model_slugs: &HashSet<String>,
) -> Result<Vec<Value>> {
    let mut templates = Vec::new();
    for (priority, (slug, display_name)) in OFFICIAL_MODELS.iter().enumerate() {
        let mut matching_models = catalogs
            .iter()
            .flat_map(|models| models.iter())
            .filter(|model| model.get("slug").and_then(Value::as_str) == Some(*slug));
        let Some(mut model) = matching_models.next().cloned() else {
            let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(
                "model_catalog.fixed_template_missing",
                json!({ "slug": slug }),
            );
            continue;
        };
        let fallbacks = matching_models.collect::<Vec<_>>();
        complete_reasoning_metadata(&mut model, &fallbacks);
        normalize_official_model(&mut model, slug, display_name, priority);
        if bundled_fast_model_slugs.contains(&model_id::key(slug)) {
            add_fast_speed_controls(&mut model);
        }
        templates.push(model);
    }
    if templates.is_empty() {
        bail!("Codex 模型模板缺少全部固定官方模型");
    }
    Ok(templates)
}

fn fill_missing_model_fields(target: &mut Value, source: &Value) {
    let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) else {
        return;
    };
    for (key, source_value) in source {
        match target.get_mut(key) {
            None => {
                target.insert(key.clone(), source_value.clone());
            }
            Some(target_value) if target_value.is_object() && source_value.is_object() => {
                fill_missing_model_fields(target_value, source_value);
            }
            Some(_) => {}
        }
    }
}

pub(crate) fn available_official_models(
    codex_home: &Path,
    catalog_dir: &Path,
    user_catalog: Option<&Path>,
    codex_app_path: &str,
) -> Result<Vec<OfficialModel>> {
    read_official_entries_for_app(codex_home, catalog_dir, user_catalog, codex_app_path).map(
        |catalog| {
            catalog
                .candidates
                .iter()
                .filter_map(official_model_from_value)
                .collect()
        },
    )
}

fn complete_reasoning_metadata(model: &mut Value, fallbacks: &[&Value]) {
    let current_efforts = reasoning_efforts_from_value(model);
    // Older Codex caches can omit this capability list or reduce it to the
    // default `low` entry. Preserve richer local lists, but repair these two
    // incomplete shapes from the best later catalog.
    let current_is_incomplete =
        current_efforts.is_empty() || (current_efforts.len() == 1 && current_efforts[0] == "low");
    if current_is_incomplete {
        let mut best_effort_count = current_efforts.len();
        let mut best_levels = None;
        for fallback in fallbacks {
            let fallback_efforts = reasoning_efforts_from_value(fallback);
            if fallback_efforts.len() > best_effort_count
                && let Some(levels) = fallback
                    .get("supported_reasoning_levels")
                    .and_then(Value::as_array)
            {
                best_effort_count = fallback_efforts.len();
                best_levels = Some(levels.clone());
            }
        }
        if let Some(levels) = best_levels {
            model["supported_reasoning_levels"] = Value::Array(levels);
        }
    }

    let supported = reasoning_efforts_from_value(model);
    let configured_default_is_valid = model
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|effort| supported.iter().any(|candidate| candidate == effort));
    if configured_default_is_valid {
        return;
    }

    let fallback_default = fallbacks.iter().find_map(|fallback| {
        fallback
            .get("default_reasoning_level")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|effort| supported.iter().any(|candidate| candidate == effort))
            .map(ToString::to_string)
    });
    if let Some(object) = model.as_object_mut() {
        object.remove("default_reasoning_level");
        if let Some(default) = fallback_default {
            object.insert("default_reasoning_level".to_string(), json!(default));
        }
    }
}

fn normalize_official_model(model: &mut Value, slug: &str, display_name: &str, priority: usize) {
    model["slug"] = json!(slug);
    model["display_name"] = json!(display_name);
    if model
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_none_or(|description| description.is_empty())
    {
        model["description"] = json!(display_name);
    }
    model["visibility"] = json!("list");
    model["priority"] = json!(priority);
    model["supported_in_api"] = json!(true);
    if model
        .get("multi_agent_version")
        .and_then(Value::as_str)
        .is_none()
    {
        match slug {
            "gpt-5.6-sol" | "gpt-5.6-terra" => {
                model["multi_agent_version"] = json!("v2");
            }
            "gpt-5.6-luna" => {
                model["multi_agent_version"] = json!("v1");
            }
            _ => {}
        }
    }
    if let Some(object) = model.as_object_mut() {
        object.remove("availability_nux");
        object.remove("upgrade");
    }
}

fn official_model_from_value(model: &Value) -> Option<OfficialModel> {
    let slug = model.get("slug")?.as_str()?.trim();
    if slug.is_empty() {
        return None;
    }
    let display_name = model
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(slug);
    Some(OfficialModel {
        slug: slug.to_string(),
        display_name: display_name.to_string(),
    })
}

fn reasoning_efforts_from_value(model: &Value) -> Vec<String> {
    model
        .get("supported_reasoning_levels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .or_else(|| level.as_str())
        })
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .fold(Vec::<String>::new(), |mut efforts, effort| {
            if !efforts.iter().any(|existing| existing == effort) {
                efforts.push(effort.to_string());
            }
            efforts
        })
}

fn third_party_reasoning_efforts_from_value(model: &Value) -> Vec<String> {
    let mut efforts = fallback_third_party_reasoning_efforts();
    let allow_ultra = third_party_template_supports_ultra(model);
    let allow_persistent = third_party_template_supports_persistent(model);
    for effort in reasoning_efforts_from_value(model) {
        let allowed = effort == "max"
            || (effort == "ultra" && allow_ultra)
            || (effort == "persistent" && allow_persistent);
        if allowed && !efforts.iter().any(|existing| existing == &effort) {
            efforts.push(effort);
        }
    }
    let slug = model.get("slug").and_then(Value::as_str).unwrap_or("");
    with_forwarded_ultra(slug, efforts)
}

/// Luna 的上游目录停在 max，但桌面档位选择器仍提供 ultra。不补上这一档时，
/// 客户端会把选中的 ultra 退回默认强度。
fn forwards_ultra_despite_template(slug: &str) -> bool {
    let key = model_id::key(route_scoped_upstream_model_id(slug));
    key.starts_with("gpt-") && model_family_key(&key) == "luna"
}

/// `gpt-6-sol` 与 `gpt-5.6-sol` 共用末尾的系列名。
fn model_family_key(slug: &str) -> &str {
    slug.rsplit_once('-')
        .map(|(_, family)| family)
        .unwrap_or(slug)
}

fn is_supported_gpt_coordination_family(slug: &str) -> bool {
    let key = model_id::key(route_scoped_upstream_model_id(slug));
    key.starts_with("gpt-") && matches!(model_family_key(&key), "astra" | "sol" | "terra" | "luna")
}

fn with_forwarded_ultra(slug: &str, mut efforts: Vec<String>) -> Vec<String> {
    if forwards_ultra_despite_template(slug)
        && efforts.iter().any(|effort| effort == "max")
        && !efforts.iter().any(|effort| effort == "ultra")
    {
        // ultra 排在 persistent 之前，与 Codex 档位选择器的顺序一致。
        if let Some(index) = efforts.iter().position(|effort| effort == "persistent") {
            efforts.insert(index, "ultra".to_string());
        } else {
            efforts.push("ultra".to_string());
        }
    }
    efforts
}

fn ensure_forwarded_ultra_level(model: &mut Value) {
    let slug = model.get("slug").and_then(Value::as_str).unwrap_or("");
    let current = reasoning_efforts_from_value(model);
    if with_forwarded_ultra(slug, current.clone())
        .iter()
        .any(|effort| effort == "ultra")
        && !current.iter().any(|effort| effort == "ultra")
        && let Some(levels) = model
            .get_mut("supported_reasoning_levels")
            .and_then(Value::as_array_mut)
    {
        let ultra = json!({
            "effort": "ultra",
            "description": reasoning_level_description("ultra"),
        });
        if let Some(index) = levels
            .iter()
            .position(|level| level.get("effort").and_then(Value::as_str) == Some("persistent"))
        {
            levels.insert(index, ultra);
        } else {
            levels.push(ultra);
        }
    }
}

fn third_party_template_supports_ultra(model: &Value) -> bool {
    third_party_template_declares(model, "ultra")
}

fn third_party_template_supports_persistent(model: &Value) -> bool {
    third_party_template_declares(model, "persistent")
}

fn third_party_template_declares(model: &Value, effort: &str) -> bool {
    model
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(is_supported_gpt_coordination_family)
        && reasoning_efforts_from_value(model)
            .iter()
            .any(|declared| declared == effort)
}

fn default_reasoning_effort_from_value(model: &Value, supported: &[String]) -> String {
    let configured = model
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| supported.iter().any(|candidate| candidate == effort));
    configured
        .map(ToString::to_string)
        .or_else(|| {
            supported
                .iter()
                .find(|effort| effort.as_str() == "low")
                .cloned()
        })
        .or_else(|| supported.first().cloned())
        .unwrap_or_else(|| "low".to_string())
}

fn fallback_third_party_reasoning_efforts() -> Vec<String> {
    THIRD_PARTY_REASONING_EFFORTS
        .iter()
        .map(|effort| (*effort).to_string())
        .collect()
}

fn is_gpt_61_sol(model: &str) -> bool {
    model_id::equal(route_scoped_upstream_model_id(model), "gpt-6.1-sol")
}

fn third_party_model_efforts(model: &str, template: Option<&Value>) -> Vec<String> {
    if is_gpt_61_sol(model) {
        // GPT-6.1 Sol 的官方能力声明包含六档；旧模板缺失时也保留该精确声明。
        // 模板另外声明 persistent 时，与同系列模型一样保留。
        let mut efforts: Vec<String> = GPT_61_SOL_REASONING_EFFORTS
            .iter()
            .map(|effort| (*effort).to_string())
            .collect();
        if template.is_some_and(third_party_template_supports_persistent) {
            efforts.push("persistent".to_string());
        }
        return efforts;
    }
    template
        .map(third_party_reasoning_efforts_from_value)
        .unwrap_or_else(fallback_third_party_reasoning_efforts)
}

fn route_scoped_upstream_model_id(model_id: &str) -> &str {
    let model_id = model_id.trim();
    crate::model_id::parse_alias(model_id)
        .map(|alias| alias.upstream_model)
        .unwrap_or(model_id)
}

fn official_entry_for_route_model<'a>(
    official_models: &'a [Value],
    route_model_id: &str,
) -> Option<&'a Value> {
    let upstream_model_id = route_scoped_upstream_model_id(route_model_id);
    official_models.iter().find(|model| {
        model
            .get("slug")
            .and_then(Value::as_str)
            .is_some_and(|slug| model_id::equal(slug, upstream_model_id))
    })
}

fn third_party_model_metadata_from_entries(
    official_entries: &[Value],
    official_templates: &[Value],
    third_party_models: &[String],
) -> Vec<ThirdPartyModelAvailability> {
    let availability = |slug: String, entry: Option<&Value>| {
        let supported_reasoning_efforts = third_party_model_efforts(&slug, entry);
        ThirdPartyModelAvailability {
            slug,
            supported_reasoning_efforts,
            default_reasoning_effort: THIRD_PARTY_DEFAULT_REASONING_EFFORT.to_string(),
        }
    };
    let mut metadata = official_entries
        .iter()
        .filter_map(|entry| {
            entry
                .get("slug")
                .and_then(Value::as_str)
                .map(|slug| availability(slug.to_string(), Some(entry)))
        })
        .collect::<Vec<_>>();
    let mut seen = metadata
        .iter()
        .map(|model| model_id::key(&model.slug))
        .collect::<HashSet<_>>();
    for model in third_party_models {
        if !seen.insert(model_id::key(model)) {
            continue;
        }
        metadata.push(availability(
            model.clone(),
            official_entry_for_route_model(official_templates, model),
        ));
    }
    metadata
}

fn official_models_from_value(value: &Value) -> Vec<Value> {
    catalog_models_from_value(value)
        .into_iter()
        .filter(|model| model.get("codey_source").and_then(Value::as_str) != Some("third_party"))
        .collect()
}

fn catalog_models_from_value(value: &Value) -> Vec<Value> {
    let Some(models) = value.get("models").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    models
        .iter()
        .filter_map(|model| {
            let slug = model.get("slug")?.as_str()?.trim();
            if slug.is_empty() || !model.is_object() || !seen.insert(model_id::key(slug)) {
                return None;
            }
            let mut model = model.clone();
            model["slug"] = json!(slug);
            Some(model)
        })
        .collect()
}

fn ensure_runtime_compatible_models(models: &[Value]) -> Result<()> {
    if source_models_are_runtime_compatible(models) {
        return Ok(());
    }
    Err(RuntimeModelCacheUnavailable.into())
}

fn model_is_runtime_source_compatible(model: &Value) -> bool {
    model_instruction_source(model).is_some() && model_has_runtime_description(model)
}

fn source_models_are_runtime_compatible(models: &[Value]) -> bool {
    !models.is_empty() && models.iter().all(model_is_runtime_source_compatible)
}

fn runtime_compatible_models(models: &[Value]) -> bool {
    !models.is_empty()
        && models.iter().all(|model| {
            model
                .get("base_instructions")
                .and_then(Value::as_str)
                .is_some()
                && model_has_runtime_description(model)
        })
}

fn model_instruction_source(model: &Value) -> Option<&str> {
    model
        .get("base_instructions")
        .and_then(Value::as_str)
        .or_else(|| {
            model
                .get("model_messages")
                .and_then(|messages| messages.get("instructions_template"))
                .and_then(Value::as_str)
        })
}

fn legacy_base_instructions(model: &Value) -> Option<String> {
    if let Some(base_instructions) = model.get("base_instructions").and_then(Value::as_str) {
        return Some(base_instructions.to_owned());
    }
    let messages = model.get("model_messages")?;
    let template = messages.get("instructions_template")?.as_str()?;
    let Some(variables) = messages
        .get("instructions_variables")
        .filter(|variables| !variables.is_null())
    else {
        return Some(template.to_owned());
    };
    let personality = variables
        .get("personality_default")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Some(template.replace(PERSONALITY_PLACEHOLDER, personality))
}

fn model_has_runtime_description(model: &Value) -> bool {
    model
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|description| !description.is_empty())
}

fn reasoning_level_description(effort: &str) -> String {
    REASONING_LEVEL_DESCRIPTIONS
        .iter()
        .find(|(known_effort, _)| *known_effort == effort)
        .map(|(_, description)| (*description).to_string())
        .unwrap_or_else(|| format!("{effort} reasoning"))
}

fn level_has_runtime_description(level: &Value) -> bool {
    level
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|description| !description.is_empty())
}

fn model_needs_description_repair(model: &Value) -> bool {
    !model_has_runtime_description(model)
        || model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|levels| {
                levels
                    .iter()
                    .any(|level| !level_has_runtime_description(level))
            })
}

fn clamp_reasoning_efforts(model: &mut Value) {
    if let Some(levels) = model
        .get_mut("supported_reasoning_levels")
        .and_then(Value::as_array_mut)
    {
        levels.retain(|level| {
            level
                .get("effort")
                .and_then(Value::as_str)
                .is_some_and(|effort| THIRD_PARTY_REASONING_EFFORT_ALLOWLIST.contains(&effort))
        });
    }
    let supported = reasoning_efforts_from_value(model);
    let default = model
        .get("default_reasoning_level")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !supported.iter().any(|effort| effort == default) {
        model["default_reasoning_level"] = json!(
            supported
                .iter()
                .find(|effort| effort.as_str() == THIRD_PARTY_DEFAULT_REASONING_EFFORT)
                .or_else(|| supported.first())
                .map(String::as_str)
                .unwrap_or(THIRD_PARTY_DEFAULT_REASONING_EFFORT)
        );
    }
}

fn ensure_catalog_compatibility(model: &mut Value) {
    if model
        .get("base_instructions")
        .and_then(Value::as_str)
        .is_none()
    {
        let instructions = legacy_base_instructions(model);
        if let Some(instructions) = instructions {
            model["base_instructions"] = json!(instructions);
        }
    }
    if !model
        .get("supports_reasoning_summaries")
        .is_some_and(Value::is_boolean)
    {
        let supports_reasoning_summaries = model
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|levels| !levels.is_empty());
        model["supports_reasoning_summaries"] = json!(supports_reasoning_summaries);
    }
}

fn expose_supported_model(model: &mut Value) {
    if model.get("visibility").and_then(Value::as_str) == Some("list") {
        model["supported_in_api"] = json!(true);
    }
}

fn declares_fast_speed_support(model: &Value) -> bool {
    model
        .get("service_tiers")
        .and_then(Value::as_array)
        .is_some_and(|tiers| {
            tiers
                .iter()
                .any(|tier| tier.get("id").and_then(Value::as_str) == Some(FAST_SERVICE_TIER_ID))
        })
        || model
            .get("additional_speed_tiers")
            .and_then(Value::as_array)
            .is_some_and(|tiers| {
                tiers
                    .iter()
                    .any(|tier| tier.as_str() == Some(FAST_SPEED_TIER_ID))
            })
}

fn add_fast_speed_controls(model: &mut Value) {
    let service_tiers = model.get_mut("service_tiers").and_then(Value::as_array_mut);
    if let Some(service_tiers) = service_tiers {
        if !service_tiers
            .iter()
            .any(|tier| tier.get("id").and_then(Value::as_str) == Some(FAST_SERVICE_TIER_ID))
        {
            service_tiers.push(json!({
                "id": FAST_SERVICE_TIER_ID,
                "name": "Fast",
                "description": "Faster responses, increased usage"
            }));
        }
    } else {
        model["service_tiers"] = json!([{
            "id": FAST_SERVICE_TIER_ID,
            "name": "Fast",
            "description": "Faster responses, increased usage"
        }]);
    }

    let speed_tiers = model
        .get_mut("additional_speed_tiers")
        .and_then(Value::as_array_mut);
    if let Some(speed_tiers) = speed_tiers {
        if !speed_tiers
            .iter()
            .any(|tier| tier.as_str() == Some(FAST_SPEED_TIER_ID))
        {
            speed_tiers.push(json!(FAST_SPEED_TIER_ID));
        }
    } else {
        model["additional_speed_tiers"] = json!([FAST_SPEED_TIER_ID]);
    }
}

fn third_party_reasoning_levels(
    model_id: &str,
    template: &Value,
    use_template_metadata: bool,
) -> Value {
    let efforts = third_party_model_efforts(model_id, use_template_metadata.then_some(template));
    Value::Array(
        efforts
            .iter()
            .map(|effort| json!({ "effort": effort, "description": reasoning_level_description(effort) }))
            .collect(),
    )
}

fn synthetic_model(
    template: &Value,
    model_id: &str,
    index: usize,
    preserve_source_runtime_metadata: bool,
) -> Value {
    let mut model = template.clone();
    if !preserve_source_runtime_metadata {
        codey_runtime_core::model_suffix::sanitize_generic_model_metadata(&mut model);
    }
    model["slug"] = json!(model_id);
    model["display_name"] = json!(model_id);
    model["description"] = json!("Third-party API model");
    model["visibility"] = json!("list");
    model["priority"] = json!(1000 + index);
    model["supported_in_api"] = json!(true);
    model["codey_source"] = json!("third_party");
    clear_compaction_identity(&mut model);
    model["default_reasoning_level"] = json!(THIRD_PARTY_DEFAULT_REASONING_EFFORT);
    model["supported_reasoning_levels"] =
        third_party_reasoning_levels(model_id, template, preserve_source_runtime_metadata);
    if let Some(object) = model.as_object_mut() {
        object.remove("availability_nux");
        object.remove("upgrade");
        // A model id that names an official template, with or without a route
        // prefix, retains that template's trusted declaration, including an
        // explicit disabled marker. Ids with no official template remain leaf
        // candidates and must not inherit multi-agent capability.
        if !preserve_source_runtime_metadata {
            object.remove("multi_agent_version");
            object.remove("multi_agent_reasoning_effort");
        }
    }
    if !preserve_source_runtime_metadata {
        model["service_tiers"] = json!([]);
        model["additional_speed_tiers"] = json!([]);
    }
    ensure_catalog_compatibility(&mut model);
    clamp_reasoning_efforts(&mut model);
    add_fast_speed_controls(&mut model);
    model
}

fn clear_compaction_identity(model: &mut Value) -> bool {
    model
        .as_object_mut()
        .is_some_and(|object| object.remove("comp_hash").is_some())
}

fn gate_synthetic_native_web_search(model: &mut Value, allowed_model_keys: &HashSet<String>) {
    if model.get("codey_source").and_then(Value::as_str) != Some("third_party") {
        return;
    }
    gate_cached_native_web_search(model, allowed_model_keys);
}

fn gate_cached_native_web_search(model: &mut Value, allowed_model_keys: &HashSet<String>) -> bool {
    let allowed = model
        .get("slug")
        .and_then(Value::as_str)
        .is_some_and(|slug| allowed_model_keys.contains(&model_id::key(slug)));
    let source_declares_search = model.get("supports_search_tool").and_then(Value::as_bool)
        == Some(true)
        && model
            .get("web_search_tool_type")
            .and_then(Value::as_str)
            .is_some_and(|tool_type| !tool_type.trim().is_empty());
    if allowed && source_declares_search {
        return false;
    }
    model.as_object_mut().is_some_and(|object| {
        let support = object.remove("supports_search_tool");
        let tool_type = object.remove("web_search_tool_type");
        support.is_some() || tool_type.is_some()
    })
}

fn read_runtime_catalog_models(catalog_dir: &Path) -> Result<Vec<Value>> {
    let path = derived_catalog_path(catalog_dir);
    let bytes = fs::read(&path)
        .with_context(|| format!("读取 Codey 运行时模型目录失败：{}", path.display()))?;
    let value: Value = serde_json::from_slice(&bytes)
        .with_context(|| format!("解析 Codey 运行时模型目录失败：{}", path.display()))?;
    if value.get("models").and_then(Value::as_array).is_none() {
        bail!("Codey 运行时模型目录缺少 models 数组");
    }
    let models = catalog_models_from_value(&value);
    if !models.is_empty() && !runtime_compatible_models(&models) {
        bail!("Codey 运行时模型目录缺少 Codex 必需字段");
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_catalog_store::DERIVED_CATALOG_FILE_NAME;

    fn official_cache() -> Value {
        let mut cache = json!({
            "client_version": "test-client",
            "models": [
                {
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "visibility": "list",
                    "priority": 1,
                    "default_reasoning_level": "low",
                    "supported_reasoning_levels": [
                        {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                        {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"}
                    ],
                    "use_responses_lite": true,
                    "tool_mode": "code_mode_only",
                    "comp_hash": "3000",
                    "default_service_tier": "priority",
                    "prefer_websockets": true,
                    "include_skills_usage_instructions": false,
                    "include_plugin_usage_instructions": true,
                    "include_apps_usage_instructions": true,
                    "experimental_supported_tools": ["gpt-5.6-only-tool"],
                    "node_repl_auto_review_required": false,
                    "node_repl_disabled": false,
                    "service_tiers": [{"id": "priority"}],
                    "additional_speed_tiers": ["fast"]
                },
                {
                    "slug": "gpt-5.5",
                    "display_name": "GPT-5.5",
                    "visibility": "list",
                    "priority": 7,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [{"effort": "low"}, {"effort": "xhigh"}],
                    "use_responses_lite": false,
                    "comp_hash": "2911",
                    "include_skills_usage_instructions": true,
                    "include_plugin_usage_instructions": true,
                    "include_apps_usage_instructions": true,
                    "experimental_supported_tools": [],
                    "node_repl_auto_review_required": false,
                    "node_repl_disabled": false,
                    "additional_speed_tiers": ["fast"]
                },
                {
                    "slug": "gpt-5.4",
                    "display_name": "GPT-5.4",
                    "visibility": "hide",
                    "priority": 16,
                    "default_reasoning_level": "medium",
                    "supported_reasoning_levels": [
                        {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                        {"effort": "xhigh"}, {"effort": "max"}
                    ],
                    "service_tiers": [{"id": "priority"}],
                    "additional_speed_tiers": ["fast"],
                    "upgrade": {"model": "gpt-5.6-sol"}
                },
                {
                    "slug": "gpt-5.3-codex-spark",
                    "display_name": "GPT-5.3-Codex-Spark",
                    "visibility": "list",
                    "priority": 30,
                    "supported_in_api": false,
                    "default_reasoning_level": "high",
                    "supported_reasoning_levels": [
                        {"effort": "low"}, {"effort": "medium"},
                        {"effort": "high"}, {"effort": "xhigh"}
                    ],
                    "service_tiers": [],
                    "additional_speed_tiers": []
                },
                {"slug": "codex-auto-review", "visibility": "hide", "priority": 43}
            ]
        });
        let bundled = codey_runtime_core::model_suffix::bundled_model_catalog().unwrap();
        for slug in ["gpt-6-astra", "gpt-5.6-terra", "gpt-5.6-luna"] {
            let exists = cache["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["slug"] == slug);
            if exists {
                continue;
            }
            let model = bundled["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["slug"] == slug)
                .unwrap()
                .clone();
            cache["models"].as_array_mut().unwrap().push(model);
        }
        for model in cache["models"].as_array_mut().unwrap() {
            let slug = model["slug"].as_str().unwrap_or("test-model").to_string();
            match slug.as_str() {
                "gpt-6-astra" | "gpt-5.6-sol" | "gpt-5.6-terra" => {
                    model["multi_agent_version"] = json!("v2");
                }
                "gpt-5.6-luna" => {
                    model["multi_agent_version"] = json!("v1");
                }
                "gpt-5.4" | "gpt-5.3-codex-spark" => {
                    model["multi_agent_version"] = json!("disabled");
                }
                _ => {
                    model.as_object_mut().unwrap().remove("multi_agent_version");
                }
            }
            model["base_instructions"] = json!(format!("test-only instructions for {slug}"));
            model["model_messages"] = json!({
                "instructions_template": "test-only template"
            });
        }
        cache
    }

    fn official_fallback_cache() -> Value {
        let mut cache = official_cache();
        let bundled = codey_runtime_core::model_suffix::bundled_model_catalog().unwrap();
        for (slug, _) in OFFICIAL_MODELS {
            if cache["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|model| model["slug"] == slug)
            {
                continue;
            }
            let mut model = bundled["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["slug"] == slug)
                .unwrap()
                .clone();
            model["base_instructions"] = json!(format!("test-only instructions for {slug}"));
            cache["models"].as_array_mut().unwrap().push(model);
        }
        cache
    }

    fn write_cache(home: &Path) {
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&official_cache()).unwrap(),
        )
        .unwrap();
    }

    fn write_cache_with_native_web_search(home: &Path) {
        let mut cache = official_cache();
        let sol = cache["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.6-sol")
            .unwrap();
        sol["supports_search_tool"] = json!(true);
        sol["web_search_tool_type"] = json!("text_and_image");
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    fn write_cache_with_template_only(home: &Path) {
        let mut cache = official_cache();
        for model in cache["models"].as_array_mut().unwrap() {
            let slug = model["slug"].as_str().unwrap_or("test-model").to_owned();
            model.as_object_mut().unwrap().remove("base_instructions");
            model["model_messages"] = json!({
                "instructions_template": "test-only prefix {{ personality }} suffix",
                "instructions_variables": {
                    "personality_default": format!("test-only default personality for {slug}"),
                    "personality_friendly": "test-only friendly personality",
                    "personality_pragmatic": "test-only pragmatic personality"
                }
            });
        }
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    fn write_cache_without_fast_metadata(home: &Path) {
        let mut cache = official_cache();
        for model in cache["models"].as_array_mut().unwrap() {
            let object = model.as_object_mut().unwrap();
            object.remove("service_tiers");
            object.remove("additional_speed_tiers");
        }
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    fn write_cache_with_prompt_fields(home: &Path) {
        let mut cache = official_cache();
        let model = &mut cache["models"][0];
        model["base_instructions"] = json!("runtime-cache-only base instructions");
        model["model_messages"] = json!({
            "instructions_template": "runtime-cache-only template",
            "instructions_variables": {
                "developer": "runtime-cache-only variable"
            }
        });
        model["compatibility"] = json!({
            "instructions_template": "runtime-cache-only nested template",
            "instructions_variables": {
                "nested": "runtime-cache-only nested variable"
            }
        });
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    fn write_cache_with_sol_reasoning_metadata(
        home: &Path,
        supported_reasoning_levels: Option<Value>,
        default_reasoning_level: Option<&str>,
    ) {
        let mut cache = official_cache();
        let sol = cache["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.6-sol")
            .unwrap();
        let object = sol.as_object_mut().unwrap();
        match supported_reasoning_levels {
            Some(levels) => {
                object.insert("supported_reasoning_levels".to_string(), levels);
            }
            None => {
                object.remove("supported_reasoning_levels");
            }
        }
        match default_reasoning_level {
            Some(default) => {
                object.insert("default_reasoning_level".to_string(), json!(default));
            }
            None => {
                object.remove("default_reasoning_level");
            }
        }
        fs::write(
            home.join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn official_order_fallback_keeps_bundled_source_order_for_equal_priorities() {
        let home = tempfile::tempdir().unwrap();
        let state = selection_state(home.path(), false, None, &[], None).unwrap();
        let positions = state
            .official_model_order
            .iter()
            .filter(|model| ["gpt-5.6-sol", "gpt-6-astra"].contains(&model.as_str()))
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(positions, ["gpt-5.6-sol", "gpt-6-astra"]);
    }

    #[test]
    fn model_state_exposes_official_priority_without_changing_saved_provider_order() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let models = cache["models"].as_array_mut().unwrap();
        for model in models.iter_mut() {
            model["priority"] = json!(20);
        }
        models[0]["priority"] = json!(90);
        models[1]["priority"] = json!(1);
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let selected = vec!["gpt-5.6-sol".to_string(), "custom".to_string()];
        let state = selection_state(home.path(), false, Some(&selected), &selected, None).unwrap();
        assert_eq!(state.third_party_models, selected);
        assert_eq!(
            state.official_model_order.first().map(String::as_str),
            Some("gpt-5.5")
        );
        assert_eq!(
            state.official_model_order.last().map(String::as_str),
            Some("gpt-5.6-sol")
        );
    }

    #[test]
    fn provider_catalog_preserves_saved_order_across_native_and_synthetic_models() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec![
            "custom-model".to_string(),
            "gpt-5.5".to_string(),
            "gpt-5.6-sol".to_string(),
        ];
        refresh_for_provider(home.path(), false, Some(&selected), &selected).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(
            models
                .iter()
                .filter_map(|m| m["slug"].as_str())
                .collect::<Vec<_>>(),
            selected
        );
        assert!(
            models
                .windows(2)
                .all(|pair| pair[0]["priority"].as_u64() < pair[1]["priority"].as_u64())
        );
    }

    #[test]
    fn gpt_6_sol_catalog_keeps_ultra_without_expanding_off_list_models() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let selected = vec!["gpt-6-sol".to_string(), "off-list-model".to_string()];
        for slug in &selected {
            let mut model = cache["models"][0].clone();
            model["slug"] = json!(slug);
            model["visibility"] = json!("hide");
            model["supported_reasoning_levels"] = json!([
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"}
            ]);
            cache["models"].as_array_mut().unwrap().push(model);
        }
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        refresh_for_provider(home.path(), false, Some(&selected), &selected).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        for (slug, expected) in [
            (
                "gpt-6-sol",
                vec!["low", "medium", "high", "xhigh", "max", "ultra"],
            ),
            (
                "off-list-model",
                vec!["low", "medium", "high", "xhigh", "max"],
            ),
        ] {
            let model = models.iter().find(|model| model["slug"] == slug).unwrap();
            assert_eq!(reasoning_efforts_from_value(model), expected, "{slug}");
        }
    }

    #[test]
    fn gpt_61_sol_keeps_six_efforts_in_provider_state_and_generated_catalog() {
        for template_levels in [0, 4, 6] {
            let home = tempfile::tempdir().unwrap();
            let mut cache = official_cache();
            if template_levels > 0 {
                let mut model = cache["models"][0].clone();
                model["slug"] = json!("gpt-6.1-sol");
                model["supported_reasoning_levels"]
                    .as_array_mut()
                    .unwrap()
                    .truncate(template_levels);
                cache["models"].as_array_mut().unwrap().push(model);
            }
            fs::write(
                home.path().join("models_cache.json"),
                serde_json::to_vec(&cache).unwrap(),
            )
            .unwrap();
            let selected = vec!["gpt-6.1-sol".to_string(), "unknown-model".to_string()];
            let state =
                selection_state(home.path(), false, Some(&selected), &selected, None).unwrap();
            let metadata = state
                .third_party_model_metadata
                .iter()
                .find(|m| m.slug == "gpt-6.1-sol")
                .unwrap();
            assert_eq!(
                metadata.supported_reasoning_efforts,
                ["low", "medium", "high", "xhigh", "max", "ultra"]
            );
            refresh_for_provider(home.path(), false, Some(&selected), &selected).unwrap();
            let catalog: Value = serde_json::from_slice(
                &fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap(),
            )
            .unwrap();
            let models = catalog["models"].as_array().unwrap();
            let sol = models.iter().find(|m| m["slug"] == "gpt-6.1-sol").unwrap();
            assert_eq!(
                reasoning_efforts_from_value(sol),
                ["low", "medium", "high", "xhigh", "max", "ultra"]
            );
            let unknown = models
                .iter()
                .find(|m| m["slug"] == "unknown-model")
                .unwrap();
            assert_eq!(
                reasoning_efforts_from_value(unknown),
                ["low", "medium", "high", "xhigh"]
            );
        }
    }

    #[test]
    fn native_visible_models_remain_available_beyond_bundled_catalog() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let mut model = cache["models"][0].clone();
        model["slug"] = json!("future-official-model");
        model["display_name"] = json!("Future official model");
        model["visibility"] = json!("list");
        cache["models"].as_array_mut().unwrap().push(model.clone());
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let state = selection_state(home.path(), true, None, &[], None).unwrap();
        assert!(
            state
                .official_models
                .iter()
                .any(|entry| entry.slug == "future-official-model" && entry.supported)
        );
        refresh_for_provider(home.path(), true, None, &[]).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        assert!(
            catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["slug"] == model["slug"])
        );
        assert_eq!(
            serde_json::from_slice::<Value>(
                &fs::read(home.path().join("models_cache.json")).unwrap()
            )
            .unwrap(),
            cache
        );
    }

    #[test]
    fn explicit_official_exclusions_hide_only_the_named_native_model() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let mut future = cache["models"][0].clone();
        future["slug"] = json!("future-official-model");
        future["display_name"] = json!("Future official model");
        cache["models"].as_array_mut().unwrap().push(future);
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();

        let state = selection_state_with_manual_models_and_exclusions(
            home.path(),
            home.path(),
            true,
            None,
            &[],
            &[],
            &["gpt-6-astra".into()],
            None,
        )
        .unwrap();

        assert!(
            !state
                .official_models
                .iter()
                .find(|model| model.slug == "gpt-6-astra")
                .unwrap()
                .supported
        );
        assert!(
            state
                .official_models
                .iter()
                .find(|model| model.slug == "future-official-model")
                .unwrap()
                .supported
        );
    }

    #[test]
    fn an_excluded_model_without_a_runtime_template_still_allows_the_official_refresh() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let stub = cache["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.3-codex-spark")
            .unwrap()
            .as_object_mut()
            .unwrap();
        stub.remove("base_instructions");
        stub.remove("model_messages");
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let excluded = vec!["gpt-5.3-codex-spark".to_string()];

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: true,
            include_official_models: true,
            upstream_models: None,
            selected_models: &[],
            excluded_official_models: &excluded,
            websocket_models: None,
            native_web_search_models: None,
            context_1m_models: None,
            user_catalog: None,
        })
        .unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let slugs = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|model| model["slug"].as_str())
            .collect::<Vec<_>>();
        assert!(slugs.contains(&"gpt-5.6-sol"));
        assert!(!slugs.contains(&"gpt-5.3-codex-spark"));
    }

    #[test]
    fn mixed_catalog_drops_prompt_free_official_stubs_without_blocking_supported_models() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let stub = cache["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.3-codex-spark")
            .unwrap()
            .as_object_mut()
            .unwrap();
        stub.remove("base_instructions");
        stub.remove("model_messages");
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let selected = vec![
            "gpt-5.6-sol".to_string(),
            "gpt-5.3-codex-spark".to_string(),
            "provider-custom-model".to_string(),
        ];

        refresh_for_provider(home.path(), false, Some(&selected), &selected).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let slugs = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|model| model["slug"].as_str())
            .collect::<Vec<_>>();
        assert!(slugs.contains(&"gpt-5.6-sol"));
        assert!(slugs.contains(&"provider-custom-model"));
        assert!(!slugs.contains(&"gpt-5.3-codex-spark"));
    }

    #[test]
    fn a_third_party_model_of_unknown_capacity_gets_a_conservative_context_budget() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec!["route/unknown-provider-model".to_string()];

        refresh_for_provider(home.path(), false, None, &selected).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let synthetic = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "route/unknown-provider-model")
            .unwrap();
        assert_eq!(synthetic["codey_context_source"], "conservative_fallback");
        assert_eq!(synthetic["context_window"], 32_768);
        assert_eq!(synthetic["max_context_window"], 32_768);
    }

    #[test]
    fn an_allowlisted_model_receives_the_1m_context_window() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec!["route/big-context-model".to_string()];
        let context_1m_models = selected.clone();

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: false,
            include_official_models: false,
            upstream_models: None,
            selected_models: &selected,
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: None,
            context_1m_models: Some(&context_1m_models),
            user_catalog: None,
        })
        .unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let model = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "route/big-context-model")
            .unwrap();
        assert_eq!(model["codey_context_source"], "legacy_1m");
        assert_eq!(model["context_window"], 1_000_000);
        assert_eq!(model["effective_context_window_percent"], 100);
    }

    #[test]
    fn astra_reasoning_levels_follow_the_native_cache_when_it_drops_a_tier() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let astra = cache["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-6-astra")
            .unwrap();
        astra["supported_reasoning_levels"]
            .as_array_mut()
            .unwrap()
            .retain(|level| level["effort"] != "ultra");
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let route = vec!["relay/gpt-6-astra".to_string()];

        refresh_for_provider(home.path(), false, Some(&route), &route).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let astra = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "relay/gpt-6-astra")
            .unwrap();
        assert_eq!(
            reasoning_efforts_from_value(astra),
            ["low", "medium", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn user_catalog_limits_official_selection_candidates() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let user_catalog = home.path().join("user-catalog.json");
        fs::write(
            &user_catalog,
            serde_json::to_vec(&json!({
                "models": [{"slug": "gpt-5.6-sol", "display_name": "Custom Sol"}]
            }))
            .unwrap(),
        )
        .unwrap();

        let state = selection_state_with_catalog_options(
            home.path(),
            home.path(),
            true,
            None,
            &[],
            &[],
            &[],
            None,
            Some(&user_catalog),
            "",
        )
        .unwrap();

        assert_eq!(state.official_model_ids, ["gpt-5.6-sol"]);
        assert_eq!(state.official_models[0].display_name, "Custom Sol");
    }

    fn assert_native_fast(model: &Value) {
        assert!(
            model["service_tiers"]
                .as_array()
                .is_some_and(|tiers| tiers.iter().any(|tier| tier["id"] == FAST_SERVICE_TIER_ID))
        );
        assert!(
            model["additional_speed_tiers"]
                .as_array()
                .is_some_and(|tiers| tiers.iter().any(|tier| tier == FAST_SPEED_TIER_ID))
        );
    }

    fn assert_no_native_fast(model: &Value) {
        assert!(!declares_fast_speed_support(model));
    }

    #[test]
    fn catalog_audit_official_fallback_list_matches_current_models() {
        assert_eq!(
            default_official_model_slugs(),
            [
                "gpt-6.1-sol",
                "gpt-6-astra",
                "gpt-6-sol",
                "gpt-6-luna",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
    }

    #[test]
    fn catalog_audit_missing_native_catalog_uses_available_bundled_templates() {
        let home = tempfile::tempdir().unwrap();
        let entries =
            read_official_entries_uncached(&[home.path().join("models_cache.json")], false, None)
                .unwrap();

        assert_eq!(
            entries
                .candidates
                .iter()
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gpt-6.1-sol",
                "gpt-6-astra",
                "gpt-6-sol",
                "gpt-6-luna",
                "gpt-5.6-sol",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
        for (slug, description) in [
            ("gpt-6.1-sol", "2x speed, increased usage"),
            ("gpt-6-sol", "1.5x speed"),
            ("gpt-6-luna", "1.5x speed"),
        ] {
            let model = entries
                .candidates
                .iter()
                .find(|model| model["slug"] == slug)
                .unwrap();
            assert_eq!(model["service_tiers"][0]["id"], "priority");
            assert_eq!(model["service_tiers"][0]["name"], "Fast");
            assert_eq!(model["service_tiers"][0]["description"], description);
            assert_eq!(model["additional_speed_tiers"], json!(["fast"]));
        }
    }

    #[test]
    fn catalog_audit_partial_templates_follow_fixed_model_order() {
        let catalogs: &[&[Value]] = &[&[
            json!({"slug": "gpt-5.6-luna"}),
            json!({"slug": "gpt-5.5"}),
            json!({"slug": "gpt-6.1-sol"}),
        ]];
        let templates = fallback_official_templates(catalogs, &HashSet::new()).unwrap();

        assert_eq!(templates.len(), 2);
        assert_eq!(templates[0]["slug"], "gpt-6.1-sol");
        assert_eq!(templates[0]["priority"], 0);
        assert_eq!(templates[1]["slug"], "gpt-5.6-luna");
        assert_eq!(templates[1]["priority"], 6);
    }

    #[test]
    fn catalog_audit_fallback_fails_without_any_fixed_template() {
        let catalogs: &[&[Value]] = &[&[json!({"slug": "gpt-5.5"})]];
        let error = fallback_official_templates(catalogs, &HashSet::new()).unwrap_err();

        assert_eq!(error.to_string(), "Codex 模型模板缺少全部固定官方模型");
    }

    #[test]
    fn catalog_audit_fallback_preserves_native_fast_and_unknown_tiers() {
        let model = json!({
            "slug": "gpt-6.1-sol",
            "service_tiers": [
                {"id": "priority", "name": "Fast", "description": "2x speed, increased usage"},
                {"id": "ultrafast", "name": "Ultrafast", "description": "Native ultrafast description"}
            ],
            "additional_speed_tiers": ["fast", "ultrafast"]
        });
        let catalogs = &[std::slice::from_ref(&model)];
        for fast_slugs in [HashSet::new(), HashSet::from(["gpt-6.1-sol".into()])] {
            let templates = fallback_official_templates(catalogs, &fast_slugs).unwrap();

            assert_eq!(templates[0]["service_tiers"], model["service_tiers"]);
            assert_eq!(
                templates[0]["additional_speed_tiers"],
                model["additional_speed_tiers"]
            );
        }
    }

    #[test]
    fn catalog_audit_added_fast_has_no_fixed_speed_multiplier() {
        let mut model = json!({
            "service_tiers": [{"id": "ultrafast", "name": "Ultrafast", "description": "Native description"}],
            "additional_speed_tiers": ["ultrafast"]
        });
        let native_tier = model["service_tiers"][0].clone();
        add_fast_speed_controls(&mut model);

        assert_native_fast(&model);
        assert_eq!(model["service_tiers"][0], native_tier);
        assert_eq!(model["service_tiers"][1]["name"], "Fast");
        let description = model["service_tiers"][1]["description"].as_str().unwrap();
        assert!(!description.is_empty());
        assert!(
            !description
                .chars()
                .any(|character| character.is_ascii_digit())
        );
        assert_eq!(
            model["additional_speed_tiers"],
            json!(["ultrafast", "fast"])
        );
        let completed = model.clone();
        add_fast_speed_controls(&mut model);
        assert_eq!(model, completed);
    }

    #[test]
    fn catalog_audit_fast_added_to_missing_metadata_has_no_fixed_multiplier() {
        let mut model = json!({});
        add_fast_speed_controls(&mut model);

        assert_native_fast(&model);
        let description = model["service_tiers"][0]["description"].as_str().unwrap();
        assert!(!description.is_empty());
        assert!(
            !description
                .chars()
                .any(|character| character.is_ascii_digit())
        );
    }

    #[test]
    fn catalog_audit_native_catalog_and_route_alias_keep_original_tiers() {
        let home = tempfile::tempdir().unwrap();
        let mut model = official_cache()["models"][0].clone();
        model["service_tiers"] = json!([
            {"id": "priority", "name": "Native Fast", "description": "2x speed, increased usage"},
            {"id": "ultrafast", "name": "Ultrafast", "description": "Native description"}
        ]);
        model["additional_speed_tiers"] = json!(["fast", "ultrafast"]);
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&json!({"models": [model.clone()]})).unwrap(),
        )
        .unwrap();
        let selected = vec!["provider/gpt-5.6-sol".into()];
        for official in [true, false] {
            assert_eq!(
                refresh_for_provider(home.path(), official, Some(&selected), &selected).unwrap(),
                1
            );
            let generated: Value = serde_json::from_slice(
                &fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap(),
            )
            .unwrap();
            let expected_slug = if official {
                "gpt-5.6-sol"
            } else {
                &selected[0]
            };
            assert_eq!(generated["models"][0]["slug"], expected_slug);
            assert_eq!(
                generated["models"][0]["service_tiers"],
                model["service_tiers"]
            );
            assert_eq!(
                generated["models"][0]["additional_speed_tiers"],
                model["additional_speed_tiers"]
            );
        }
    }

    #[test]
    fn catalog_audit_explicit_catalog_without_native_cache_is_not_replaced() {
        let home = tempfile::tempdir().unwrap();
        let user_path = home.path().join("user-catalog.json");
        let mut model = official_cache()["models"][0].clone();
        model["slug"] = json!("user-only-model");
        model["display_name"] = json!("User Model");
        let original = serde_json::to_vec(&json!({
            "models": [model]
        }))
        .unwrap();
        fs::write(&user_path, &original).unwrap();

        let models =
            available_official_models(home.path(), home.path(), Some(&user_path), "").unwrap();

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].slug, "user-only-model");
        assert_eq!(models[0].display_name, "User Model");
        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: true,
            include_official_models: true,
            upstream_models: None,
            selected_models: &[],
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: None,
            context_1m_models: None,
            user_catalog: Some(&user_path),
        })
        .unwrap();
        let generated: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        assert_eq!(generated["models"].as_array().unwrap().len(), 1);
        assert_eq!(generated["models"][0]["slug"], "user-only-model");
        assert_eq!(fs::read(user_path).unwrap(), original);
    }

    #[test]
    fn official_catalog_keeps_native_visible_order_and_completed_fast_metadata() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        assert_eq!(
            refresh_for_provider(home.path(), true, None, &[]).unwrap(),
            6
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gpt-5.6-sol",
                "gpt-5.5",
                "gpt-5.3-codex-spark",
                "gpt-6-astra",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
        assert!(models.iter().all(|model| model["visibility"] == "list"));
        let sol = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(sol["multi_agent_version"], "v2");
        let efforts = sol["supported_reasoning_levels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|level| level["effort"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(efforts, ["low", "medium", "high", "xhigh", "max", "ultra"]);
        assert_eq!(sol["service_tiers"][0]["id"], "priority");
        assert_eq!(sol["supports_reasoning_summaries"], true);
        let gpt_55 = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.5")
            .unwrap();
        assert_eq!(gpt_55["service_tiers"][0]["id"], "priority");
        assert!(gpt_55.get("multi_agent_version").is_none());
        let luna = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.6-luna")
            .unwrap();
        assert_eq!(luna["multi_agent_version"], "v1");
        assert!(models.iter().all(|model| model["slug"] != "gpt-5.4"));
        assert!(models.iter().all(|model| model["slug"] != "gpt-5.4-mini"));
        let spark = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.3-codex-spark")
            .unwrap();
        assert_eq!(spark["supported_in_api"], true);
        assert_eq!(spark["supports_reasoning_summaries"], true);
        assert_no_native_fast(spark);
        assert_eq!(
            models
                .iter()
                .filter(|model| declares_fast_speed_support(model))
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gpt-5.6-sol",
                "gpt-5.5",
                "gpt-6-astra",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
    }

    #[test]
    fn generated_catalog_preserves_official_multi_agent_markers() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        let marker = |slug: &str| {
            models
                .iter()
                .find(|model| model["slug"] == slug)
                .and_then(|model| model.get("multi_agent_version"))
                .and_then(Value::as_str)
        };

        assert_eq!(marker("gpt-6-astra"), Some("v2"));
        assert_eq!(marker("gpt-5.6-sol"), Some("v2"));
        assert_eq!(marker("gpt-5.6-terra"), Some("v2"));
        assert_eq!(marker("gpt-5.6-luna"), Some("v1"));
        assert_eq!(marker("gpt-5.4"), None);
        assert_eq!(marker("gpt-5.5"), None);
    }

    #[test]
    fn generated_catalog_keeps_leaf_models_without_v2_coordinator_markers() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec![
            "gpt-5.6-luna".into(),
            "gpt-5.4".into(),
            "provider-custom-model".into(),
        ];

        refresh_for_provider(home.path(), false, Some(&upstream), &upstream).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        let luna = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.6-luna")
            .unwrap();
        assert_eq!(luna["multi_agent_version"], "v1");
        let gpt_54 = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.4")
            .unwrap();
        assert_eq!(gpt_54["multi_agent_version"], "disabled");
        assert_eq!(
            reasoning_efforts_from_value(gpt_54),
            ["low", "medium", "high", "xhigh", "max"]
        );
        let custom = models
            .iter()
            .find(|model| model["slug"] == "provider-custom-model")
            .unwrap();
        assert!(custom.get("multi_agent_version").is_none());
    }

    #[test]
    fn luna_forwards_ultra_even_when_the_template_stops_at_max() {
        let luna = json!({
            "slug": "gpt-5.6-luna",
            "default_reasoning_level": "medium",
            "base_instructions": "luna instructions",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}
            ]
        });
        assert_eq!(
            third_party_reasoning_efforts_from_value(&luna),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        let routed = json!({
            "slug": "provider/gpt-6-luna",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}
            ]
        });
        assert!(
            third_party_reasoning_efforts_from_value(&routed)
                .iter()
                .any(|effort| effort == "ultra")
        );

        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        for model in cache["models"].as_array_mut().unwrap() {
            if model["slug"] == "gpt-5.6-luna" {
                model["default_reasoning_level"] = json!("medium");
                model["supported_reasoning_levels"] = json!([
                    {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                    {"effort": "xhigh"}, {"effort": "max"}
                ]);
            }
        }
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        refresh_for_provider(home.path(), true, None, &[]).unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let written = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "gpt-5.6-luna")
            .unwrap();
        assert_eq!(
            reasoning_efforts_from_value(written),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );

        let state =
            selection_state(home.path(), true, None, &["gpt-5.6-luna".into()], None).unwrap();
        let metadata = state
            .official_models
            .iter()
            .find(|model| model.slug == "gpt-5.6-luna")
            .unwrap();
        assert!(
            metadata
                .supported_reasoning_efforts
                .iter()
                .any(|effort| effort == "ultra")
        );
        assert_eq!(metadata.default_reasoning_effort, "medium");
    }

    #[test]
    fn third_party_persistent_follows_the_template_for_gpt_coordination_families() {
        let astra = json!({
            "slug": "gpt-6.3-astra",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"},
                {"effort": "persistent"}
            ]
        });
        assert_eq!(
            third_party_reasoning_efforts_from_value(&astra),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );

        let custom = json!({
            "slug": "provider-custom-model",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "ultra"}, {"effort": "persistent"}
            ]
        });
        assert_eq!(
            third_party_reasoning_efforts_from_value(&custom),
            ["low", "medium", "high", "xhigh"]
        );

        let mut luna = json!({
            "slug": "gpt-6.3-luna",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}, {"effort": "persistent"}
            ]
        });
        assert_eq!(
            third_party_reasoning_efforts_from_value(&luna),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        ensure_forwarded_ultra_level(&mut luna);
        assert_eq!(
            reasoning_efforts_from_value(&luna),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );

        let persistent_sol_61 = json!({
            "slug": "gpt-6.1-sol",
            "supported_reasoning_levels": [{"effort": "persistent"}]
        });
        assert_eq!(
            third_party_model_efforts("gpt-6.1-sol", Some(&persistent_sol_61)),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        assert_eq!(
            third_party_model_efforts("gpt-6.1-sol", None),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
    }

    #[test]
    fn third_party_catalog_keeps_persistent_declared_by_the_official_template() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        cache["models"].as_array_mut().unwrap().push(json!({
            "slug": "gpt-6.3-astra",
            "display_name": "GPT-6.3-Astra",
            "visibility": "list",
            "priority": 0,
            "default_reasoning_level": "low",
            "base_instructions": "gpt-6.3-astra instructions",
            "supported_reasoning_levels": [
                {"effort": "low"}, {"effort": "medium"}, {"effort": "high"},
                {"effort": "xhigh"}, {"effort": "max"}, {"effort": "ultra"},
                {"effort": "persistent"}
            ]
        }));
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let upstream = vec!["gpt-6.3-astra".to_string()];

        refresh_for_provider(home.path(), false, Some(&upstream), &upstream).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let astra = catalog["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "gpt-6.3-astra")
            .unwrap();
        assert_eq!(
            reasoning_efforts_from_value(astra),
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
        let state = selection_state(home.path(), false, Some(&upstream), &upstream, None).unwrap();
        let metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "gpt-6.3-astra")
            .unwrap();
        assert_eq!(
            metadata.supported_reasoning_efforts,
            [
                "low",
                "medium",
                "high",
                "xhigh",
                "max",
                "ultra",
                "persistent"
            ]
        );
    }

    #[test]
    fn generated_catalog_preserves_required_fields_from_the_local_native_cache() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_prompt_fields(home.path());

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let model = &catalog["models"][0];
        assert_eq!(
            model["base_instructions"],
            "runtime-cache-only base instructions"
        );
        assert_eq!(
            model["model_messages"]["instructions_template"],
            "runtime-cache-only template"
        );
        assert_eq!(
            model["compatibility"]["instructions_variables"]["nested"],
            "runtime-cache-only nested variable"
        );
        assert!(is_available(home.path()));
    }

    #[test]
    fn fallback_catalog_does_not_invent_astra_multi_agent_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut catalog = official_fallback_cache();
        let astra = catalog["models"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|model| model["slug"] == "gpt-6-astra")
            .unwrap();
        astra.as_object_mut().unwrap().remove("multi_agent_version");
        astra
            .as_object_mut()
            .unwrap()
            .remove("multi_agent_reasoning_effort");
        fs::write(
            home.path().join(DERIVED_CATALOG_FILE_NAME),
            serde_json::to_vec(&catalog).unwrap(),
        )
        .unwrap();

        runtime_source::stamp_catalog(home.path(), "").unwrap();
        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let generated: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let astra = generated["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|model| model["slug"] == "gpt-6-astra")
            .unwrap();
        assert!(astra.get("multi_agent_version").is_none());
        assert!(astra.get("multi_agent_reasoning_effort").is_none());
    }

    #[test]
    fn generated_catalog_derives_base_instructions_from_the_local_template() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_template_only(home.path());

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert!(models.iter().all(|model| {
            let template = model["model_messages"]["instructions_template"]
                .as_str()
                .unwrap();
            let personality =
                model["model_messages"]["instructions_variables"]["personality_default"]
                    .as_str()
                    .unwrap();
            model["base_instructions"] == template.replace(PERSONALITY_PLACEHOLDER, personality)
        }));
        assert!(is_available(home.path()));
    }

    #[test]
    fn generated_catalog_fills_missing_or_empty_official_descriptions() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        let models = cache["models"].as_array_mut().unwrap();
        models
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.6-sol")
            .unwrap()["description"] = json!("Local Sol description");
        models
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.5")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("description");
        models
            .iter_mut()
            .find(|model| model["slug"] == "gpt-5.6-terra")
            .unwrap()["description"] = json!("   ");
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert!(models.iter().all(|model| {
            model
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|description| !description.is_empty())
        }));
        let sol = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(sol["description"], "Local Sol description");
        for slug in ["gpt-5.5", "gpt-5.6-terra"] {
            let model = models.iter().find(|model| model["slug"] == slug).unwrap();
            assert_eq!(model["description"], model["display_name"]);
        }
    }

    #[test]
    fn incomplete_local_reasoning_metadata_is_completed_from_fallback_catalog() {
        let cases = [
            (None, None, "low"),
            (None, Some("xhigh"), "xhigh"),
            (
                Some(json!([{"effort": "low", "description": "local low"}])),
                Some("low"),
                "low",
            ),
        ];

        for (supported_reasoning_levels, default_reasoning_level, expected_default) in cases {
            let home = tempfile::tempdir().unwrap();
            write_cache_with_sol_reasoning_metadata(
                home.path(),
                supported_reasoning_levels,
                default_reasoning_level,
            );

            let state = selection_state(home.path(), true, None, &[], None).unwrap();
            let sol_state = state
                .official_models
                .iter()
                .find(|model| model.slug == "gpt-5.6-sol")
                .unwrap();
            assert_eq!(
                sol_state.supported_reasoning_efforts,
                ["low", "medium", "high", "xhigh", "max", "ultra"]
            );
            assert_eq!(sol_state.default_reasoning_effort, expected_default);

            refresh_for_provider(home.path(), true, None, &[]).unwrap();
            let catalog: Value = serde_json::from_slice(
                &fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap(),
            )
            .unwrap();
            let sol = catalog["models"]
                .as_array()
                .unwrap()
                .iter()
                .find(|model| model["slug"] == "gpt-5.6-sol")
                .unwrap();
            assert_eq!(
                reasoning_efforts_from_value(sol),
                ["low", "medium", "high", "xhigh", "max", "ultra"]
            );
            assert_eq!(sol["default_reasoning_level"], expected_default);
            assert_eq!(
                sol["base_instructions"],
                "test-only instructions for gpt-5.6-sol"
            );
            assert_eq!(
                sol["model_messages"]["instructions_template"],
                "test-only template"
            );
        }
    }

    #[test]
    fn explicit_nontrivial_local_reasoning_metadata_remains_authoritative() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_sol_reasoning_metadata(
            home.path(),
            Some(json!([
                {"effort": "low", "description": "local low"},
                {"effort": "xhigh", "description": "local xhigh"}
            ])),
            Some("xhigh"),
        );

        let state = selection_state(home.path(), true, None, &[], None).unwrap();
        let sol = state
            .official_models
            .iter()
            .find(|model| model.slug == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(sol.supported_reasoning_efforts, ["low", "xhigh"]);
        assert_eq!(sol.default_reasoning_effort, "xhigh");
    }

    #[cfg(unix)]
    #[test]
    fn generated_catalog_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let mode = fs::metadata(home.path().join(DERIVED_CATALOG_FILE_NAME))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn native_cache_without_fast_metadata_inherits_bundled_official_capabilities() {
        let home = tempfile::tempdir().unwrap();
        write_cache_without_fast_metadata(home.path());

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(
            models
                .iter()
                .filter(|model| declares_fast_speed_support(model))
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gpt-5.6-sol",
                "gpt-5.5",
                "gpt-6-astra",
                "gpt-5.6-terra",
                "gpt-5.6-luna",
            ]
        );
        assert!(models.iter().all(|model| model["slug"] != "gpt-5.4-mini"));
        let spark = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.3-codex-spark")
            .unwrap();
        assert_no_native_fast(spark);
    }

    #[test]
    fn third_party_catalog_keeps_selected_order_for_official_and_configured_models() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_template_only(home.path());
        let upstream = vec![
            "gpt-5.6-sol".into(),
            "gpt-5.4".into(),
            "gpt-5.3-codex-spark".into(),
            "claude-sonnet".into(),
        ];
        let selected = upstream.clone();

        assert_eq!(
            refresh_for_provider(home.path(), false, Some(&upstream), &selected,).unwrap(),
            4
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model["slug"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "gpt-5.6-sol",
                "gpt-5.4",
                "gpt-5.3-codex-spark",
                "claude-sonnet",
            ]
        );
        assert_eq!(
            models[0]["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level["effort"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        let gpt_54 = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.4")
            .unwrap();
        assert_eq!(gpt_54["visibility"], "list");
        assert!(gpt_54.get("upgrade").is_none());
        let spark = models
            .iter()
            .find(|model| model["slug"] == "gpt-5.3-codex-spark")
            .unwrap();
        assert_eq!(spark["supported_in_api"], true);
        assert_no_native_fast(spark);
        let custom = models.last().unwrap();
        assert_eq!(custom["slug"], "claude-sonnet");
        assert_eq!(custom["codey_source"], "third_party");
        assert!(custom.get("multi_agent_version").is_none());
        assert_eq!(
            custom["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|level| level["effort"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["low", "medium", "high", "xhigh"]
        );
        assert_eq!(custom["supports_reasoning_summaries"], true);
        let custom_template = custom["model_messages"]["instructions_template"]
            .as_str()
            .unwrap();
        let custom_personality =
            custom["model_messages"]["instructions_variables"]["personality_default"]
                .as_str()
                .unwrap();
        assert_eq!(
            custom["base_instructions"],
            custom_template.replace(PERSONALITY_PLACEHOLDER, custom_personality)
        );
        assert_native_fast(custom);
        assert_native_fast(
            models
                .iter()
                .find(|model| model["slug"] == "gpt-5.6-sol")
                .unwrap(),
        );
        assert_native_fast(
            models
                .iter()
                .find(|model| model["slug"] == "gpt-5.4")
                .unwrap(),
        );
    }

    #[test]
    fn route_aliases_use_matching_official_runtime_metadata_and_sanitize_unknown_models() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec![
            "openai/gpt-6-astra".into(),
            "openai/gpt-5.6-sol".into(),
            "openai/gpt-5.5".into(),
            "provider/custom-model".into(),
        ];

        assert_eq!(
            refresh_for_provider(home.path(), false, Some(&selected), &selected).unwrap(),
            4
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();

        let astra = models
            .iter()
            .find(|model| model["slug"] == "openai/gpt-6-astra")
            .unwrap();
        assert_eq!(astra["multi_agent_version"], "v2");
        assert_eq!(astra["multi_agent_reasoning_effort"], "xhigh");
        assert_eq!(
            reasoning_efforts_from_value(astra),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );

        let gpt_56 = models
            .iter()
            .find(|model| model["slug"] == "openai/gpt-5.6-sol")
            .unwrap();
        assert_eq!(gpt_56["use_responses_lite"], true);
        assert_eq!(gpt_56["tool_mode"], "code_mode_only");
        assert!(gpt_56.get("comp_hash").is_none());
        assert_eq!(gpt_56["default_service_tier"], "priority");
        assert_eq!(gpt_56["prefer_websockets"], true);
        assert_eq!(gpt_56["include_skills_usage_instructions"], false);
        assert_eq!(
            gpt_56["experimental_supported_tools"],
            json!(["gpt-5.6-only-tool"])
        );
        assert_eq!(
            reasoning_efforts_from_value(gpt_56),
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(gpt_56["multi_agent_version"], "v2");
        assert_eq!(
            gpt_56["base_instructions"],
            "test-only instructions for gpt-5.6-sol"
        );

        let gpt_55 = models
            .iter()
            .find(|model| model["slug"] == "openai/gpt-5.5")
            .unwrap();
        assert_eq!(gpt_55["use_responses_lite"], false);
        assert!(gpt_55.get("tool_mode").is_none());
        assert!(gpt_55.get("comp_hash").is_none());
        assert_eq!(gpt_55["include_skills_usage_instructions"], true);
        assert_eq!(gpt_55["experimental_supported_tools"], json!([]));
        assert_eq!(
            reasoning_efforts_from_value(gpt_55),
            ["low", "medium", "high", "xhigh"]
        );
        assert!(gpt_55.get("multi_agent_version").is_none());
        assert_eq!(
            gpt_55["base_instructions"],
            "test-only instructions for gpt-5.5"
        );

        let custom = models
            .iter()
            .find(|model| model["slug"] == "provider/custom-model")
            .unwrap();
        assert_eq!(custom["use_responses_lite"], false);
        for field in [
            "tool_mode",
            "multi_agent_version",
            "multi_agent_reasoning_effort",
            "comp_hash",
            "default_service_tier",
            "prefer_websockets",
            "reasoning_summary_format",
            "auto_review_model_override",
            "node_repl_auto_review_required",
            "node_repl_disabled",
        ] {
            assert!(
                custom.get(field).is_none(),
                "unknown model inherited model-specific field {field}"
            );
        }
        assert_eq!(custom["include_skills_usage_instructions"], true);
        assert_eq!(custom["include_plugin_usage_instructions"], true);
        assert_eq!(custom["include_apps_usage_instructions"], true);
        assert_eq!(custom["experimental_supported_tools"], json!([]));
        assert_eq!(
            reasoning_efforts_from_value(custom),
            ["low", "medium", "high", "xhigh"]
        );
        assert!(custom["auto_compact_token_limit"].is_null());
    }

    #[test]
    fn websocket_preference_is_isolated_per_route_model_alias() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec![
            "route-ws/gpt-5.6-sol".to_string(),
            "route-http/gpt-5.6-sol".to_string(),
        ];
        let websocket_models = vec!["route-ws/gpt-5.6-sol".to_string()];

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: false,
            include_official_models: false,
            upstream_models: Some(&selected),
            selected_models: &selected,
            excluded_official_models: &[],
            websocket_models: Some(&websocket_models),
            native_web_search_models: None,
            context_1m_models: None,
            user_catalog: None,
        })
        .unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        let websocket = models
            .iter()
            .find(|model| model["slug"] == "route-ws/gpt-5.6-sol")
            .unwrap();
        let http = models
            .iter()
            .find(|model| model["slug"] == "route-http/gpt-5.6-sol")
            .unwrap();

        assert_eq!(websocket["prefer_websockets"], true);
        assert_eq!(http["prefer_websockets"], false);
    }

    #[test]
    fn native_web_search_is_gated_by_route_and_source_model_metadata() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_native_web_search(home.path());
        let selected = vec![
            "route-search/gpt-5.6-sol".to_string(),
            "route-off/gpt-5.6-sol".to_string(),
            "route-search/claude-opus-5".to_string(),
        ];
        let native_web_search_models = vec![
            "route-search/gpt-5.6-sol".to_string(),
            "route-search/claude-opus-5".to_string(),
        ];

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: false,
            include_official_models: false,
            upstream_models: Some(&selected),
            selected_models: &selected,
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: Some(&native_web_search_models),
            context_1m_models: None,
            user_catalog: None,
        })
        .unwrap();
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        let search = models
            .iter()
            .find(|model| model["slug"] == "route-search/gpt-5.6-sol")
            .unwrap();
        let disabled = models
            .iter()
            .find(|model| model["slug"] == "route-off/gpt-5.6-sol")
            .unwrap();
        let unknown = models
            .iter()
            .find(|model| model["slug"] == "route-search/claude-opus-5")
            .unwrap();

        assert_eq!(search["supports_search_tool"], true);
        assert!(search["web_search_tool_type"].is_string());
        for model in [disabled, unknown] {
            assert!(model.get("supports_search_tool").is_none());
            assert!(model.get("web_search_tool_type").is_none());
        }
    }

    #[test]
    fn cached_catalog_fallback_removes_stale_native_web_search_metadata() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_native_web_search(home.path());
        let selected = vec!["route-search/gpt-5.6-sol".to_string()];

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: home.path(),
            catalog_dir: home.path(),
            official_provider: false,
            include_official_models: false,
            upstream_models: Some(&selected),
            selected_models: &selected,
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: Some(&selected),
            context_1m_models: None,
            user_catalog: None,
        })
        .unwrap();
        let path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        let mut stale: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        stale["codey_runtime_source"] = json!({"version": "test"});
        assert_eq!(stale["models"][0]["supports_search_tool"], true);
        assert!(stale["models"][0]["web_search_tool_type"].is_string());
        stale["models"][0]
            .as_object_mut()
            .unwrap()
            .remove("codey_source");
        fs::write(&path, serde_json::to_vec_pretty(&stale).unwrap()).unwrap();

        assert!(
            prepare_cached_catalog_for_native_web_search(home.path(), &[], &[]).unwrap(),
            "a valid cached catalog should remain usable after stale capabilities are removed"
        );
        let sanitized: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            sanitized["codey_runtime_source"],
            stale["codey_runtime_source"]
        );
        assert!(sanitized["models"][0].get("supports_search_tool").is_none());
        assert!(sanitized["models"][0].get("web_search_tool_type").is_none());
        let sanitized_bytes = fs::read(&path).unwrap();

        assert!(prepare_cached_catalog_for_native_web_search(home.path(), &[], &[]).unwrap());
        assert_eq!(fs::read(&path).unwrap(), sanitized_bytes);
    }

    #[test]
    fn third_party_catalog_does_not_inherit_a_high_only_template() {
        let home = tempfile::tempdir().unwrap();
        write_cache_with_sol_reasoning_metadata(
            home.path(),
            Some(json!([{"effort": "high"}])),
            Some("high"),
        );
        let selected = vec!["provider-fast-coder".into()];

        assert_eq!(
            refresh_for_provider(home.path(), false, Some(&selected), &selected,).unwrap(),
            1
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let model = &catalog["models"][0];
        assert_eq!(model["slug"], "provider-fast-coder");
        assert_eq!(
            reasoning_efforts_from_value(model),
            ["low", "medium", "high", "xhigh"]
        );
        assert_eq!(
            model["default_reasoning_level"],
            THIRD_PARTY_DEFAULT_REASONING_EFFORT
        );
        for level in model["supported_reasoning_levels"].as_array().unwrap() {
            assert!(
                level_has_runtime_description(level),
                "{} level lacks the runtime-required description",
                level["effort"]
            );
        }
    }

    #[test]
    fn configured_provider_model_survives_a_missing_upstream_snapshot() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let selected = vec!["provider-fast-coder".into()];

        assert_eq!(
            refresh_for_provider(home.path(), false, None, &selected,).unwrap(),
            selection_state(home.path(), true, None, &[], None)
                .unwrap()
                .official_model_ids
                .len()
                + 1
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        let models = catalog["models"].as_array().unwrap();
        let model = models.first().unwrap();
        assert_eq!(model["slug"], "provider-fast-coder");
        assert_eq!(model["codey_source"], "third_party");
        assert_eq!(model["visibility"], "list");
        assert_eq!(model["supported_in_api"], true);
        assert_native_fast(model);
        assert!(
            !model["supported_reasoning_levels"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn prompt_free_cold_start_falls_back_instead_of_writing_an_invalid_catalog() {
        let home = tempfile::tempdir().unwrap();

        let error = refresh_for_provider(home.path(), true, None, &[]).unwrap_err();

        assert!(error.to_string().contains("模型缓存缺少运行时必需字段"));
        assert!(is_runtime_model_cache_unavailable(&error));
        assert!(!home.path().join(DERIVED_CATALOG_FILE_NAME).exists());
        assert!(!is_available(home.path()));
        let state = selection_state(home.path(), true, None, &[], None).unwrap();
        assert_eq!(state.official_models.len(), OFFICIAL_MODELS.len());
    }

    #[test]
    fn prompt_free_existing_catalog_is_not_reused_as_a_runtime_fallback() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&codey_runtime_core::model_suffix::bundled_model_catalog().unwrap())
                .unwrap(),
        )
        .unwrap();

        assert!(!is_available(home.path()));
    }

    #[test]
    fn existing_catalog_without_description_is_not_reused_as_a_runtime_fallback() {
        let home = tempfile::tempdir().unwrap();
        let mut catalog = official_cache();
        for model in catalog["models"].as_array_mut().unwrap() {
            model["description"] = json!(model["display_name"].as_str().unwrap_or("Model"));
        }
        catalog["models"][0]
            .as_object_mut()
            .unwrap()
            .remove("description");
        let path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, serde_json::to_vec(&catalog).unwrap()).unwrap();

        assert!(!is_available(home.path()));
    }

    #[test]
    fn startup_repair_fills_legacy_catalog_descriptions_once() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "models": [
                    {
                        "slug": "model-a",
                        "display_name": "Model A",
                        "base_instructions": "instructions",
                        "supported_reasoning_levels": [
                            { "effort": "low" },
                            { "effort": "high", "description": "Existing level" }
                        ]
                    },
                    {
                        "slug": "model-b",
                        "description": "   ",
                        "base_instructions": "instructions"
                    },
                    {
                        "slug": "model-c",
                        "display_name": "Model C",
                        "description": "Existing description",
                        "base_instructions": "instructions"
                    }
                ]
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(repair_missing_descriptions(home.path(), home.path()).unwrap());

        let repaired: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(repaired["models"][0]["description"], "Model A");
        assert_eq!(
            repaired["models"][0]["supported_reasoning_levels"][0]["description"],
            "Fast responses with lighter reasoning"
        );
        assert_eq!(
            repaired["models"][0]["supported_reasoning_levels"][1]["description"],
            "Existing level"
        );
        assert_eq!(repaired["models"][1]["description"], "model-b");
        assert_eq!(repaired["models"][2]["description"], "Existing description");
        assert!(is_available(home.path()));
        let repaired_contents = fs::read(&path).unwrap();

        assert!(!repair_missing_descriptions(home.path(), home.path()).unwrap());
        assert_eq!(fs::read(&path).unwrap(), repaired_contents);
    }

    #[test]
    fn startup_repair_leaves_unrepairable_catalog_untouched() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = serde_json::to_vec(&json!({
            "models": [{
                "base_instructions": "instructions"
            }]
        }))
        .unwrap();
        fs::write(&path, &original).unwrap();

        let error = repair_missing_descriptions(home.path(), home.path()).unwrap_err();

        assert!(error.to_string().contains("无法自动补全 description"));
        assert_eq!(fs::read(&path).unwrap(), original);
    }

    #[test]
    fn cold_start_replaces_stale_codey_fast_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut stale_catalog = official_fallback_cache();
        for model in stale_catalog["models"].as_array_mut().unwrap() {
            add_fast_speed_controls(model);
        }
        let catalog_path = home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
        fs::write(&catalog_path, serde_json::to_vec(&stale_catalog).unwrap()).unwrap();
        runtime_source::stamp_catalog(home.path(), "").unwrap();

        refresh_for_provider(home.path(), true, None, &[]).unwrap();

        let catalog: Value = serde_json::from_slice(&fs::read(catalog_path).unwrap()).unwrap();
        let models = catalog["models"].as_array().unwrap();
        for slug in ["gpt-5.4-mini", "gpt-5.3-codex-spark"] {
            assert!(
                models.iter().all(|model| model["slug"] != slug),
                "{slug} is retired and a stale fast flag must not bring it back"
            );
        }
    }

    #[test]
    fn synced_empty_provider_catalog_hides_every_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = Vec::<String>::new();
        assert_eq!(
            refresh_for_provider(home.path(), false, Some(&upstream), &[],).unwrap(),
            0
        );
        let catalog: Value =
            serde_json::from_slice(&fs::read(home.path().join(DERIVED_CATALOG_FILE_NAME)).unwrap())
                .unwrap();
        assert_eq!(catalog["models"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn unsynced_third_party_provider_does_not_invent_official_models() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        let state = selection_state(home.path(), false, None, &[], None).unwrap();

        assert!(state.official_models.is_empty());
        assert!(state.third_party_models.is_empty());
        assert!(state.default_model.is_empty());
    }

    #[test]
    fn synced_third_party_provider_keeps_official_looking_ids_route_scoped() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["gpt-5.6-sol".into(), "gpt-5.4".into(), "third-model".into()];
        let state = selection_state_with_manual_models(
            home.path(),
            home.path(),
            false,
            Some(&upstream),
            &["gpt-5.6-sol".into(), "gpt-5.4".into(), "third-model".into()],
            &["third-model".into()],
            None,
        )
        .unwrap();

        assert!(state.official_models.is_empty());
        assert_eq!(
            state.third_party_models,
            ["gpt-5.6-sol", "gpt-5.4", "third-model"]
        );
        let sol_metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(
            sol_metadata.supported_reasoning_efforts,
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        let gpt_54_metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "gpt-5.4")
            .unwrap();
        assert_eq!(
            gpt_54_metadata.supported_reasoning_efforts,
            ["low", "medium", "high", "xhigh", "max"]
        );
        let custom_metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "third-model")
            .unwrap();
        assert_eq!(
            custom_metadata.supported_reasoning_efforts,
            ["low", "medium", "high", "xhigh"]
        );
        assert_eq!(state.manual_third_party_models, ["third-model"]);
        assert_eq!(state.default_model, "gpt-5.6-sol");
    }

    #[test]
    fn synced_empty_provider_marks_official_models_and_configured_models_unavailable() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = Vec::new();

        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &["provider-fast-coder".into()],
            None,
        )
        .unwrap();

        assert!(state.official_models.is_empty());
        assert!(state.third_party_models.is_empty());
        assert!(state.upstream_models.is_empty());
        assert!(state.default_model.is_empty());
    }

    #[test]
    fn selection_state_does_not_enable_unselected_upstream_models() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["gpt-5.4".into(), "codex-auto-review".into()];
        let state = selection_state(home.path(), false, Some(&upstream), &[], None).unwrap();

        assert!(state.official_models.is_empty());
        assert!(state.third_party_models.is_empty());
        assert!(state.default_model.is_empty());
    }

    #[test]
    fn synced_provider_keeps_selected_spark_as_a_route_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["gpt-5.3-codex-spark".into()];

        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &["gpt-5.3-codex-spark".into()],
            None,
        )
        .unwrap();

        assert!(state.official_models.is_empty());
        assert_eq!(state.third_party_models, ["gpt-5.3-codex-spark"]);
        let spark_metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "gpt-5.3-codex-spark")
            .unwrap();
        assert_eq!(
            spark_metadata.supported_reasoning_efforts,
            ["low", "medium", "high", "xhigh"]
        );
        let sol_metadata = state
            .third_party_model_metadata
            .iter()
            .find(|model| model.slug == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(
            sol_metadata.supported_reasoning_efforts,
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(state.default_model, "gpt-5.3-codex-spark");
    }

    #[test]
    fn selection_state_resolves_a_leftover_alias_to_the_upstream_id() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        let state =
            selection_state(home.path(), true, None, &[], Some("openai/gpt-6-astra")).unwrap();

        assert_eq!(state.first_available_model(), Some("gpt-5.6-sol"));
        assert_eq!(state.default_model, "gpt-6-astra");
        assert!(
            state
                .official_models
                .iter()
                .any(|model| model.slug == "gpt-6-astra" && model.supported)
        );
    }

    #[test]
    fn selection_state_keeps_a_slash_containing_third_party_id() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["org/model-a".into(), "model-a".into(), "live-model".into()];

        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &upstream,
            Some("org/model-a"),
        )
        .unwrap();

        assert_eq!(state.default_model, "org/model-a");
    }

    #[test]
    fn selection_state_uses_requested_default_when_available() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec![
            "GPT-5.6-SOL".into(),
            "gpt-5.6-luna".into(),
            "Third-Model".into(),
        ];
        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &[
                "third-model".into(),
                "THIRD-MODEL".into(),
                "gpt-5.6-luna".into(),
            ],
            Some("THIRD-MODEL"),
        )
        .unwrap();

        assert_eq!(state.default_model, "third-model");
        assert_eq!(
            state.available_model(" GPT-5.6-LUNA "),
            Some("gpt-5.6-luna")
        );
        assert_eq!(state.available_model("third-model"), Some("third-model"));
        assert_eq!(state.available_model("gpt-5.4"), None);
        assert!(state.official_models.is_empty());
    }

    #[test]
    fn leftover_alias_missing_from_the_current_list_falls_back_to_the_first_available_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        let state = selection_state(
            home.path(),
            true,
            None,
            &[],
            Some("openai/not-a-real-model"),
        )
        .unwrap();

        assert_eq!(state.default_model, "gpt-5.6-sol");
    }

    #[test]
    fn saved_default_missing_from_current_provider_falls_back_to_the_first_available_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["live-model".to_string()];
        let state = selection_state_with_manual_models(
            home.path(),
            home.path(),
            false,
            Some(&upstream),
            &["live-model".into()],
            &[],
            Some("gone-model"),
        )
        .unwrap();

        assert_eq!(state.default_model, "live-model");
    }

    #[test]
    fn official_exclusions_mark_only_the_remaining_model_as_supported() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let excluded = available_official_models(home.path(), home.path(), None, "")
            .unwrap()
            .into_iter()
            .map(|model| model.slug)
            .filter(|slug| slug != "gpt-5.6-sol" && slug != "gpt-5.3-codex-spark")
            .collect::<Vec<_>>();

        let state = selection_state_with_manual_models_and_exclusions(
            home.path(),
            home.path(),
            true,
            None,
            &[],
            &[],
            &excluded,
            Some("gpt-5.6-luna"),
        )
        .unwrap();

        assert_eq!(state.default_model, "gpt-5.6-sol");
        assert!(
            state
                .official_models
                .iter()
                .find(|model| model.slug == "gpt-5.6-sol")
                .is_some_and(|model| model.supported)
        );
        for slug in &excluded {
            assert!(
                state
                    .official_models
                    .iter()
                    .any(|model| model.slug == *slug && !model.supported),
                "{slug} should stay excluded"
            );
        }
        assert!(
            state
                .official_models
                .iter()
                .any(|model| model.slug == "gpt-5.3-codex-spark" && model.supported),
            "a cache-visible model outside the fixed official list stays selectable"
        );
    }

    #[test]
    fn leftover_alias_does_not_revive_an_excluded_official_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let excluded = available_official_models(home.path(), home.path(), None, "")
            .unwrap()
            .into_iter()
            .map(|model| model.slug)
            .filter(|slug| slug != "gpt-5.6-sol" && slug != "gpt-5.3-codex-spark")
            .collect::<Vec<_>>();

        let state = selection_state_with_manual_models_and_exclusions(
            home.path(),
            home.path(),
            true,
            None,
            &[],
            &[],
            &excluded,
            Some("openai/gpt-6-astra"),
        )
        .unwrap();

        assert_eq!(state.default_model, "gpt-5.6-sol");
        assert!(
            state
                .official_models
                .iter()
                .find(|model| model.slug == "gpt-6-astra")
                .is_some_and(|model| !model.supported)
        );
    }

    #[test]
    fn selection_state_falls_back_from_unavailable_default_to_first_route_model() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());
        let upstream = vec!["gpt-5.6-sol".into(), "third-model".into()];
        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &["third-model".into()],
            Some("missing-model"),
        )
        .unwrap();

        assert_eq!(state.default_model, "third-model");
    }

    #[test]
    fn selection_exposes_every_model_available_on_the_current_route() {
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&official_cache()).unwrap(),
        )
        .unwrap();
        let upstream = vec![
            "gpt-5.6-sol".into(),
            "gpt-5.6-terra".into(),
            "gpt-5.6-luna".into(),
            "third-model".into(),
        ];

        let state = selection_state(home.path(), false, Some(&upstream), &upstream, None).unwrap();

        for model in &upstream {
            assert!(state.available_model(model).is_some(), "{model}");
        }
        assert_eq!(state.available_model("gpt-5.4"), None);
    }

    #[test]
    fn selection_ignores_a_stale_shared_cache_client_version() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = official_cache();
        cache["client_version"] = json!("0.146.1");
        fs::write(
            home.path().join("models_cache.json"),
            serde_json::to_vec(&cache).unwrap(),
        )
        .unwrap();
        let upstream = vec![
            "gpt-5.6-sol".into(),
            "gpt-5.6-luna".into(),
            "third-model".into(),
        ];

        let state = selection_state(
            home.path(),
            false,
            Some(&upstream),
            &["gpt-5.6-luna".into(), "third-model".into()],
            None,
        )
        .unwrap();

        assert_eq!(state.available_model("gpt-5.6-luna"), Some("gpt-5.6-luna"));
        assert_eq!(state.available_model("third-model"), Some("third-model"));
    }

    #[test]
    fn selection_does_not_depend_on_a_generated_runtime_catalog() {
        let home = tempfile::tempdir().unwrap();
        write_cache(home.path());

        let state = selection_state(home.path(), true, None, &[], None).unwrap();

        assert!(!home.path().join(DERIVED_CATALOG_FILE_NAME).exists());
        for model in &state.official_models {
            assert_eq!(
                state.available_model(&model.slug),
                Some(model.slug.as_str())
            );
        }
        assert!(state.first_available_model().is_some());
    }

    #[test]
    fn selection_reads_the_derived_catalog_outside_codex_home() {
        let root = tempfile::tempdir().unwrap();
        let codex_home = root.path().join("codex");
        let catalog_dir = root.path().join("codey/model-catalogs");
        fs::create_dir_all(&codex_home).unwrap();
        fs::create_dir_all(&catalog_dir).unwrap();
        fs::write(
            derived_catalog_path(&catalog_dir),
            serde_json::to_vec(&json!({
                "models": [{
                    "slug": "gpt-5.6-sol",
                    "display_name": "GPT-5.6-Sol",
                    "description": "Split-dir sol",
                    "supported_reasoning_levels": [
                        {"effort": "low", "description": "local low"},
                        {"effort": "xhigh", "description": "local xhigh"}
                    ],
                    "default_reasoning_level": "xhigh"
                }]
            }))
            .unwrap(),
        )
        .unwrap();

        runtime_source::stamp_catalog(&catalog_dir, "").unwrap();
        let missed = selection_state_with_manual_models(
            &codex_home,
            &codex_home,
            true,
            None,
            &[],
            &[],
            None,
        )
        .unwrap();
        let missed_sol = missed
            .official_models
            .iter()
            .find(|model| model.slug == "gpt-5.6-sol")
            .unwrap();
        assert_ne!(
            missed_sol.supported_reasoning_efforts.as_slice(),
            ["low", "xhigh"]
        );

        let state = selection_state_with_manual_models(
            &codex_home,
            &catalog_dir,
            true,
            None,
            &[],
            &[],
            None,
        )
        .unwrap();
        let sol = state
            .official_models
            .iter()
            .find(|model| model.slug == "gpt-5.6-sol")
            .unwrap();
        assert_eq!(sol.supported_reasoning_efforts, ["low", "xhigh"]);
        assert_eq!(sol.default_reasoning_effort, "xhigh");
    }

    #[test]
    fn catalog_snapshot_restores_existing_content_and_removes_new_content() {
        let existing_home = tempfile::tempdir().unwrap();
        let existing_path = existing_home.path().join(DERIVED_CATALOG_FILE_NAME);
        fs::create_dir_all(existing_path.parent().unwrap()).unwrap();
        fs::write(&existing_path, b"original catalog\n").unwrap();
        let existing_snapshot = snapshot(existing_home.path()).unwrap();
        fs::write(&existing_path, b"replacement catalog\n").unwrap();

        restore_snapshot(existing_snapshot).unwrap();

        assert_eq!(fs::read(&existing_path).unwrap(), b"original catalog\n");

        let new_home = tempfile::tempdir().unwrap();
        let new_path = new_home.path().join(DERIVED_CATALOG_FILE_NAME);
        let new_snapshot = snapshot(new_home.path()).unwrap();
        fs::create_dir_all(new_path.parent().unwrap()).unwrap();
        fs::write(&new_path, b"new catalog\n").unwrap();

        restore_snapshot(new_snapshot).unwrap();

        assert!(!new_path.exists());
    }

    #[test]
    fn refresh_writes_the_derived_catalog_outside_codex_home() {
        let root = tempfile::tempdir().unwrap();
        let codex_home = root.path().join("codex");
        let catalog_dir = root.path().join("codey/model-catalogs");
        fs::create_dir_all(&codex_home).unwrap();
        write_cache(&codex_home);

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: &codex_home,
            catalog_dir: &catalog_dir,
            official_provider: true,
            include_official_models: true,
            upstream_models: None,
            selected_models: &[],
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: None,
            context_1m_models: None,
            user_catalog: None,
        })
        .unwrap();

        assert!(derived_catalog_path(&catalog_dir).exists());
        assert!(!codex_home.join("model-catalogs").exists());
    }

    #[test]
    fn refresh_merges_a_user_catalog_without_changing_its_bytes() {
        let root = tempfile::tempdir().unwrap();
        let codex_home = root.path().join("codex");
        let catalog_dir = root.path().join("codey/model-catalogs");
        fs::create_dir_all(&codex_home).unwrap();
        write_cache(&codex_home);
        let user_path = root.path().join("user-catalog.json");
        let user_bytes = serde_json::to_vec_pretty(&json!({
            "models": [{
                "slug": "gpt-5.6-sol",
                "display_name": "Custom Sol"
            }]
        }))
        .unwrap();
        fs::write(&user_path, &user_bytes).unwrap();

        refresh_catalog(CatalogRefreshArgs {
            codex_app_path: "",
            codex_home: &codex_home,
            catalog_dir: &catalog_dir,
            official_provider: true,
            include_official_models: true,
            upstream_models: None,
            selected_models: &[],
            excluded_official_models: &[],
            websocket_models: None,
            native_web_search_models: None,
            context_1m_models: None,
            user_catalog: Some(&user_path),
        })
        .unwrap();

        assert_eq!(fs::read(&user_path).unwrap(), user_bytes);
        let derived: Value =
            serde_json::from_slice(&fs::read(derived_catalog_path(&catalog_dir)).unwrap()).unwrap();
        assert_eq!(derived["models"][0]["display_name"], "Custom Sol");
        assert!(derived["models"][0].get("description").is_some());
        assert_eq!(derived["models"].as_array().unwrap().len(), 1);
        assert!(!codex_home.join("config.toml").exists());
    }
}

#[cfg(test)]
#[test]
fn custom_context_overlay_preserves_source_and_uses_immutable_versions() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("custom.json");
    let original = json!({
        "revision": "user-owned",
        "models": [
            {"slug": "GPT-5.6-SOL", "context_window": 1000000,
             "base_instructions": "Keep user instructions", "custom_field": [1, 2]},
            {"slug": "unmodified", "context_window": 1000000,
             "effective_context_window_percent": 95}
        ]
    });
    let source_bytes = serde_json::to_vec(&original).unwrap();
    fs::write(&source, &source_bytes).unwrap();
    let mut policies = BTreeMap::from([(
        "gpt-5.6-sol".into(),
        crate::config::ModelContextConfig {
            context_window_tokens: 272_000,
            auto_compact_token_limit: Some(220_000),
            reserve_output_tokens: Some(16_000),
        },
    )]);
    let first = prepare_context_catalog_overlay(home.path(), &source, &policies, &[]).unwrap();
    assert_ne!(first, source);
    assert_eq!(
        first,
        prepare_context_catalog_overlay(home.path(), &source, &policies, &[]).unwrap()
    );
    let first_bytes = fs::read(&first).unwrap();
    let first_value: Value = serde_json::from_slice(&first_bytes).unwrap();
    let mut expected = original.clone();
    apply_model_context(&mut expected["models"][0], policies.values().next()).unwrap();
    assert_eq!(first_value, expected);
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    policies
        .get_mut("gpt-5.6-sol")
        .unwrap()
        .context_window_tokens = 400_000;
    let second = prepare_context_catalog_overlay(home.path(), &source, &policies, &[]).unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(&first).unwrap(), first_bytes);
    assert_eq!(
        prepare_context_catalog_overlay(home.path(), &source, &BTreeMap::new(), &[]).unwrap(),
        source
    );
    assert_eq!(fs::read(&source).unwrap(), source_bytes);
    let mut updated = original;
    updated["models"][0]["base_instructions"] = json!("Updated by user");
    fs::write(&source, serde_json::to_vec(&updated).unwrap()).unwrap();
    let third = prepare_context_catalog_overlay(home.path(), &source, &policies, &[]).unwrap();
    assert_ne!(second, third);
    let latest: Value = serde_json::from_slice(&fs::read(third).unwrap()).unwrap();
    assert_eq!(latest["models"][0]["base_instructions"], "Updated by user");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&first).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[cfg(test)]
#[test]
fn custom_context_overlay_rejects_missing_ambiguous_or_invalid_models() {
    let home = tempfile::tempdir().unwrap();
    let source = home.path().join("custom.json");
    let policies = BTreeMap::from([(
        "route/model".into(),
        crate::config::ModelContextConfig {
            context_window_tokens: 128_000,
            auto_compact_token_limit: None,
            reserve_output_tokens: None,
        },
    )]);
    for (catalog, message) in [
        (json!({"models": []}), "缺少已启用的预算模型"),
        (
            json!({"models": [{"slug": "other/model"}]}),
            "缺少已启用的预算模型",
        ),
        (
            json!({"models": [{"slug": "route/model"}, {"slug": "ROUTE/MODEL"}]}),
            "预算模型重复",
        ),
        (json!({"models": {}}), "缺少 models 数组"),
    ] {
        let bytes = serde_json::to_vec(&catalog).unwrap();
        fs::write(&source, &bytes).unwrap();
        let error =
            prepare_context_catalog_overlay(home.path(), &source, &policies, &[]).unwrap_err();
        assert!(error.to_string().contains(message), "{error}");
        assert_eq!(
            error.is::<ContextBudgetCatalogError>(),
            message != "缺少 models 数组"
        );
        assert!(!anyhow::anyhow!(error.to_string()).is::<ContextBudgetCatalogError>());
        assert_eq!(fs::read(&source).unwrap(), bytes);
        assert!(!home.path().join("context-overrides").exists());
    }
    fs::write(&source, b"not json").unwrap();
    let error = render_context_catalog_overlay(&source, &policies).unwrap_err();
    assert!(!error.is::<ContextBudgetCatalogError>());
    assert!(
        render_context_catalog_overlay(&source, &BTreeMap::new())
            .unwrap()
            .is_none()
    );
    let original = br#"{"models":[{"slug":"route/model"}]}"#;
    fs::write(&source, original).unwrap();
    let mut invalid = policies;
    invalid
        .get_mut("route/model")
        .unwrap()
        .auto_compact_token_limit = Some(128_000);
    let error = prepare_context_catalog_overlay(home.path(), &source, &invalid, &[]).unwrap_err();
    assert!(error.is::<ContextBudgetCatalogError>());
    assert_eq!(fs::read(&source).unwrap(), original);
    assert!(!home.path().join("context-overrides").exists());
}

#[cfg(test)]
#[test]
fn removed_context_budget_restores_declaration_or_enabled_legacy_1m() {
    let dir = tempfile::tempdir().unwrap();
    let original = json!({"slug": "example", "context_window": 272000,
        "max_context_window": 1000000, "effective_context_window_percent": 95,
        "codey_context_source": "official_catalog"});
    write_derived_catalog(dir.path(), &json!({"models": [original.clone()]})).unwrap();
    let contexts = BTreeMap::from([(
        "example".into(),
        crate::config::ModelContextConfig {
            context_window_tokens: 128000,
            auto_compact_token_limit: Some(100000),
            reserve_output_tokens: Some(16000),
        },
    )]);
    apply_catalog_contexts(dir.path(), &contexts, &[]).unwrap();
    assert_eq!(
        read_derived_catalog(dir.path()).unwrap()["models"][0]["context_window"],
        128000
    );
    apply_catalog_contexts(dir.path(), &BTreeMap::new(), &[]).unwrap();
    let mut restored = read_derived_catalog(dir.path()).unwrap()["models"][0].clone();
    restored
        .as_object_mut()
        .unwrap()
        .remove("codey_context_base");
    assert_eq!(restored, original);
    apply_catalog_contexts(dir.path(), &BTreeMap::new(), &["example".into()]).unwrap();
    assert_eq!(
        read_derived_catalog(dir.path()).unwrap()["models"][0]["context_window"],
        1000000
    );
}

#[cfg(test)]
#[path = "model_catalog/overlay_tests.rs"]
mod overlay_tests;

#[cfg(test)]
#[path = "model_catalog/compaction_tests.rs"]
mod compaction_tests;
