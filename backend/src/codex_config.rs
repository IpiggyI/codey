use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

use crate::codex_config_guidance::{
    CODEY_FASTCTX_GUIDANCE, ROOT_AGENT_COLLABORATION_USAGE_HINT_VERSIONS,
    ROOT_AGENT_MULTI_AGENT_MODE_HINT, SUBAGENT_TASK_BOUNDARY_GUARD,
    append_root_agent_collaboration_usage_hint, remove_codey_fastctx_guidance,
    remove_subagent_guidance, root_agent_collaboration_usage_hint, subagent_source_config,
};
use crate::config::{
    CodeyConfig, SUBAGENT_REASONING_EFFORTS, SUBAGENT_ROLE_DEFAULT, SUBAGENT_ROLE_IDS,
    SubagentRoleConfig, default_config_path,
};
#[cfg(test)]
use crate::config::{DEFAULT_SUBAGENT_MODEL, DEFAULT_SUBAGENT_REASONING_EFFORT};
use crate::fs_util::timestamp_millis;
use anyhow::{Context, Result, bail};
use codey_runtime_core::config_manager::ConfigManager;
use serde::{Deserialize, Serialize};
use toml_edit::{Array, ArrayOfTables, DocumentMut, InlineTable, Item, Table, Value, value};

mod fastctx;
mod fs_io;
mod repair;
mod runtime_role_transaction;

pub(crate) use repair::{ConfigRepairFailure, check_codex_config, repair_codex_config};

use fastctx::{
    apply_fastctx_guidance_to_table, arguments_have_codey_fastctx_marker,
    disable_fast_context_tools, enable_fast_context_tools, fast_context_tools_status_from_document,
    remove_guidance_from_table,
};
#[cfg(test)]
use fastctx::{configured_user_fastctx_server_id, direct_only_tool_namespaces, mcp_server_exists};
use fs_io::{
    atomic_write, create_private_dir_all, read_optional, remove_optional, write_private_file,
};
use runtime_role_transaction::refresh_runtime_subagent_roles_at;

pub const CHATGPT_CODEX_BASE_URL: &str = "https://chatgpt.com/backend-api/codex";
pub(crate) const BUILTIN_OPENAI_PROVIDER_ID: &str = "openai";
const CODEY_FASTCTX_SERVER_ID: &str = "codey_fastctx";
const CODEY_FASTCTX_NAMESPACE: &str = "mcp__codey_fastctx";
const CODEY_FASTCTX_ARG_MARKER: &str = "--codey-fastctx-mcp";
const CODEY_FASTCTX_HOST_TOKEN_LIMIT: i64 = 60_000;
const CODEY_FASTCTX_TOKEN_BUDGET: usize = 54_000;
const CODEY_FASTCTX_GREP_TOKEN_BUDGET: usize = 10_800;
const CODEY_FASTCTX_GLOB_TOKEN_BUDGET: usize = 5_400;
const CODEY_FASTCTX_STARTUP_TIMEOUT_SECONDS: i64 = 120;
const CODEY_FASTCTX_TOOL_TIMEOUT_SECONDS: i64 = 300;
const DEFAULT_SUBAGENT_MAX_CONCURRENCY: i64 = 2;
const APPLIED_HOOKS_JSON_FILE: &str = "applied-hooks.json";
const CODEY_CONSTRAINTS_DIR: &str = "codex-constraints";
const CODEY_RETIRED_ROOT_INSTRUCTIONS_FILE: &str = "root-instructions.md";
const CODEY_FASTCTX_INSTRUCTIONS_FILE: &str = "fastctx-instructions.md";
const CODEY_COLLABORATION_HINT_FILE: &str = "collaboration-hint.md";
const CODEY_SUBAGENT_SOURCE_FILE: &str = "subagent.toml";
const CODEY_RUNTIME_DEFAULT_AGENT_FILE: &str = "runtime/default-agent.toml";
const CODEY_SUBAGENT_SOURCES_DIR: &str = "agents";
const CODEY_RUNTIME_AGENTS_DIR: &str = "runtime/agents";
const CODEY_HOOKS_DESCRIPTION: &str = "Codey runtime routing and coordination hooks.";
const CODEY_RUNTIME_CONFIG_LOCK_FILE: &str = "codex-runtime-config.lock";

mod overview;
pub(crate) use overview::runtime_overview_items;
const RUNTIME_CONFIG_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const RUNTIME_CONFIG_LOCK_RETRY: Duration = Duration::from_millis(10);
const RUNTIME_AGENT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeConfigLease {
    #[serde(default)]
    launch_id: String,
    backup_dir: PathBuf,
    #[serde(default = "lease_default_true")]
    local_router_applied: bool,
    #[serde(default)]
    fastctx_command: Option<PathBuf>,
    #[serde(default)]
    subagent_optimization_applied: bool,
    #[serde(default)]
    subagent_model: String,
    #[serde(default)]
    subagent_reasoning_effort: String,
    #[serde(default)]
    subagent_roles: BTreeMap<String, SubagentRoleConfig>,
    #[serde(default)]
    registered_subagent_roles: Vec<String>,
    #[serde(default)]
    runtime_home: PathBuf,
    #[serde(default)]
    runtime_agent_schema_version: u32,
    #[serde(default)]
    runtime_agent_hashes: BTreeMap<String, String>,
    #[serde(default)]
    runtime_hooks_applied: bool,
    #[serde(default)]
    original_hooks_file_exists: bool,
}

fn lease_default_true() -> bool {
    true
}

pub fn codex_home() -> &'static Path {
    static CODEX_HOME: OnceLock<PathBuf> = OnceLock::new();
    CODEX_HOME
        .get_or_init(codey_runtime_core::default_codex_home_dir)
        .as_path()
}

fn read_codex_config(path: &Path) -> Result<Option<Vec<u8>>> {
    let snapshot = ConfigManager::new(path).load()?;
    Ok(snapshot.exists().then(|| snapshot.raw().to_vec()))
}

fn read_codex_config_document(path: &Path) -> Result<DocumentMut> {
    let snapshot = ConfigManager::new(path).load()?;
    Ok(if snapshot.exists() {
        snapshot.document().clone()
    } else {
        DocumentMut::new()
    })
}

fn codex_config_matches(path: &Path, expected: Option<&[u8]>) -> Result<bool> {
    Ok(read_codex_config(path)?.as_deref() == expected)
}

fn lease_marker_path() -> PathBuf {
    default_config_path().with_file_name("codex-lease.json")
}

#[cfg(any(windows, test))]
pub(crate) fn cli_wrapper_lease_id(config_path: &Path) -> Result<String> {
    let state: RuntimeConfigLease =
        serde_json::from_slice(&fs::read(config_path.with_file_name("codex-lease.json"))?)?;
    anyhow::ensure!(!state.launch_id.is_empty(), "Codex 运行租约缺少启动标识");
    Ok(state.launch_id)
}

pub(crate) fn codey_model_catalog_dir() -> PathBuf {
    lease_marker_path().with_file_name("model-catalogs")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfiguredModelCatalog {
    Unset,
    User(PathBuf),
    CodeyOwned,
}

pub(crate) fn configured_model_catalog(
    home: &Path,
    catalog_dir: &Path,
) -> Result<ConfiguredModelCatalog> {
    let config_path = home.join("config.toml");
    let Some(bytes) = read_codex_config(&config_path)? else {
        return Ok(ConfiguredModelCatalog::Unset);
    };
    let existing = str::from_utf8(&bytes).context("Codex config.toml 不是 UTF-8")?;
    let document = parse_document(existing)?;
    let Some(raw) = document
        .get("model_catalog_json")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(ConfiguredModelCatalog::Unset);
    };
    if crate::model_catalog::is_codey_owned_model_catalog_path(raw, home, catalog_dir) {
        return Ok(ConfiguredModelCatalog::CodeyOwned);
    }
    let path = Path::new(raw);
    Ok(ConfiguredModelCatalog::User(if path.is_absolute() {
        path.to_path_buf()
    } else {
        home.join(path)
    }))
}

pub(crate) fn configured_user_model_catalog_path(
    home: &Path,
    catalog_dir: &Path,
) -> Result<Option<PathBuf>> {
    Ok(match configured_model_catalog(home, catalog_dir)? {
        ConfiguredModelCatalog::User(path) => Some(path),
        ConfiguredModelCatalog::Unset | ConfiguredModelCatalog::CodeyOwned => None,
    })
}

struct RuntimeConfigLock {
    file: fs::File,
}

impl RuntimeConfigLock {
    fn acquire(marker: &Path) -> Result<Self> {
        Self::acquire_with_timeout(marker, RUNTIME_CONFIG_LOCK_TIMEOUT)
    }

    fn acquire_with_timeout(marker: &Path, timeout: Duration) -> Result<Self> {
        let parent = marker
            .parent()
            .expect("runtime config marker paths must include a file name");
        create_private_dir_all(parent)?;
        let lock_path = parent.join(CODEY_RUNTIME_CONFIG_LOCK_FILE);
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        options.mode(0o600);
        let file = options.open(&lock_path).with_context(|| {
            format!("打开 Codey Codex 运行时配置锁失败：{}", lock_path.display())
        })?;
        let started = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    let elapsed = started.elapsed();
                    if elapsed >= timeout {
                        bail!(
                            "等待 Codey Codex 运行时配置锁超过 {} 毫秒：{}",
                            timeout.as_millis(),
                            lock_path.display()
                        );
                    }
                    thread::sleep(RUNTIME_CONFIG_LOCK_RETRY.min(timeout.saturating_sub(elapsed)));
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| {
                        format!("获取 Codey Codex 运行时配置锁失败：{}", lock_path.display())
                    });
                }
            }
        }
    }
}

impl Drop for RuntimeConfigLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub(crate) struct RuntimeRouterConfigOptions<'a> {
    pub model_catalog_path: Option<&'a Path>,
    pub default_model: Option<&'a str>,
    pub fast_context_tools: bool,
    pub subagent_optimization: bool,
    pub scope_guard: bool,
    pub subagent_model: &'a str,
    pub subagent_reasoning_effort: &'a str,
    pub subagent_roles: Option<&'a BTreeMap<String, SubagentRoleConfig>>,
    pub subagent_catalog: crate::subagent_policy::SubagentCatalogSnapshot,
}

#[derive(Debug)]
pub(crate) struct AppliedRuntimeRouterConfig {
    pub runtime_config_overrides: Vec<String>,
    pub fast_context_tools_active: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FastContextToolsStatus {
    pub user_configured: bool,
    pub detection_failed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
}

struct RouterApplyOptions<'a> {
    model_catalog_path: Option<&'a Path>,
    default_model: Option<&'a str>,
    fastctx_command: Option<&'a Path>,
    subagent_optimization: bool,
    scope_guard: bool,
    subagent_model: &'a str,
    subagent_reasoning_effort: &'a str,
    subagent_roles: Option<&'a BTreeMap<String, SubagentRoleConfig>>,
    subagent_catalog: crate::subagent_policy::SubagentCatalogSnapshot,
    marker: &'a Path,
    backup_root: &'a Path,
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeAgentRegistration {
    pub(crate) role: String,
    description: String,
    config_file: PathBuf,
    content_sha256: String,
}

impl RuntimeAgentRegistration {
    pub(crate) fn config_file(&self) -> &Path {
        &self.config_file
    }

    pub(crate) fn description(&self) -> &str {
        &self.description
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RuntimeAgentPlan {
    pub(crate) registration: RuntimeAgentRegistration,
    pub(crate) contents: Vec<u8>,
    pub(crate) source_path: Option<PathBuf>,
}

pub(crate) fn apply_runtime_router_config(
    home: &Path,
    options: RuntimeRouterConfigOptions<'_>,
    config: &crate::config::CodeyConfig,
) -> Result<AppliedRuntimeRouterConfig> {
    let marker = lease_marker_path();
    let _runtime_config_lock = RuntimeConfigLock::acquire(&marker)?;
    let backup_root = marker.with_file_name("codex-backups");
    let fastctx_command = resolve_fastctx_command(options.fast_context_tools);
    let model_catalog_path = options.model_catalog_path;
    let default_model = options.default_model;
    if !cfg!(any(windows, target_os = "macos")) {
        bail!(
            "当前平台尚不能把 Codey Provider 配置限定到单次 Codex 进程；为避免修改用户 config.toml，已取消启动"
        );
    }
    // Runtime values stay command-local `-c` overlays. Codey never writes a
    // request-destination provider table into the user's config.toml.
    let applied = apply_isolated_runtime_router_config_for_channels(
        home,
        RouterApplyOptions {
            model_catalog_path,
            default_model,
            fastctx_command: fastctx_command.as_deref(),
            subagent_optimization: options.subagent_optimization,
            scope_guard: options.scope_guard,
            subagent_model: options.subagent_model,
            subagent_reasoning_effort: options.subagent_reasoning_effort,
            subagent_roles: options.subagent_roles,
            subagent_catalog: options.subagent_catalog,
            marker: &marker,
            backup_root: &backup_root,
        },
        config,
    )?;
    crate::subagent_gate::spawn_stale_session_state_sweep(home);
    Ok(applied)
}

fn apply_isolated_runtime_router_config_for_channels(
    home: &Path,
    options: RouterApplyOptions<'_>,
    config: &crate::config::CodeyConfig,
) -> Result<AppliedRuntimeRouterConfig> {
    let channel_overrides = crate::channels::runtime_overrides(home, config)?;
    let mut applied = apply_isolated_runtime_router_config(home, options)?;
    applied.runtime_config_overrides.extend(channel_overrides);
    Ok(applied)
}
const FASTCTX_SERVER_BINARY: &str = if cfg!(windows) {
    "codey-fastctx.exe"
} else {
    "codey-fastctx"
};

/// FastCtx 以 sidecar 程序随 Codey 一起分发，主程序因此不携带内嵌分词器
/// 常量。启用了 FastCtx 但 sidecar 缺失时降级为本次不注册该工具：损失的是
/// 可选增强，而中止启动会让 Codex 完全用不了；缺失会记入错误日志便于定位
/// 打包问题。
fn resolve_fastctx_command(fast_context_tools: bool) -> Option<PathBuf> {
    if !fast_context_tools {
        return None;
    }
    match fastctx_server_command() {
        Ok(command) => Some(command),
        Err(error) => {
            eprintln!("Codey 本次未启用 FastCtx：{error:#}");
            crate::error_log::record_failure(
                "fastctx_sidecar_missing",
                "resolve_fastctx_command",
                format!("{error:#}"),
                serde_json::json!({}),
            );
            None
        }
    }
}

fn fastctx_server_command() -> Result<PathBuf> {
    let current = std::env::current_exe().context("定位 Codey FastCtx 服务失败")?;
    current
        .parent()
        .map(|dir| dir.join(FASTCTX_SERVER_BINARY))
        .filter(|path| path.is_file())
        .ok_or_else(|| {
            anyhow::anyhow!("未在 Codey 程序目录找到 FastCtx 服务程序 {FASTCTX_SERVER_BINARY}")
        })
}

fn apply_isolated_runtime_router_config(
    home: &Path,
    options: RouterApplyOptions<'_>,
) -> Result<AppliedRuntimeRouterConfig> {
    let RouterApplyOptions {
        model_catalog_path,
        default_model,
        fastctx_command,
        subagent_optimization,
        scope_guard,
        subagent_model,
        subagent_reasoning_effort,
        subagent_roles,
        subagent_catalog,
        marker,
        backup_root,
    } = options;
    fs::create_dir_all(home)?;
    let config_path = home.join("config.toml");
    let snapshot = ConfigManager::new(&config_path).load()?;
    let original_config = snapshot.exists().then(|| snapshot.raw());
    let mut effective_document = snapshot.document().clone();
    // Codex resolves this path from the app-server working directory, which is
    // `/` for the packaged macOS app, rather than from CODEX_HOME.
    let catalog_dir = marker.with_file_name("model-catalogs");
    patch_document_with_fastctx_mode(
        &mut effective_document,
        RouterPatchOptions {
            config_path: &config_path,
            catalog_dir: &catalog_dir,
            model_catalog_path,
            default_model,
            fastctx_command,
            subagent_optimization,
            subagent_model,
            subagent_reasoning_effort,
            scope_guard,
        },
    )?;
    update_model_catalog_reference(
        &mut effective_document,
        home,
        &catalog_dir,
        model_catalog_path,
    );
    let fastctx_namespace = effective_document
        .get("mcp_servers")
        .and_then(Item::as_table)
        .and_then(|servers| servers.get(CODEY_FASTCTX_SERVER_ID))
        .and_then(Item::as_table)
        .is_some_and(fastctx_table_server_is_codey_owned)
        .then_some(CODEY_FASTCTX_NAMESPACE);

    let constraints_dir = marker.with_file_name(CODEY_CONSTRAINTS_DIR);
    create_private_dir_all(&constraints_dir)?;
    let fastctx_instructions = if fastctx_namespace.is_some() {
        rebuild_constraint_file(
            &constraints_dir.join(CODEY_FASTCTX_INSTRUCTIONS_FILE),
            CODEY_FASTCTX_GUIDANCE,
        )?;
        Some(CODEY_FASTCTX_GUIDANCE.to_string())
    } else {
        None
    };
    let runtime_roles =
        runtime_subagent_roles(subagent_roles, subagent_model, subagent_reasoning_effort);
    let registered_subagent_roles = if subagent_optimization {
        SUBAGENT_ROLE_IDS
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    remove_optional(&constraints_dir.join(CODEY_RETIRED_ROOT_INSTRUCTIONS_FILE))?;
    let (collaboration_hint, runtime_agents) = if subagent_optimization {
        let collaboration_hint = root_agent_collaboration_usage_hint();
        rebuild_constraint_file(
            &constraints_dir.join(CODEY_COLLABORATION_HINT_FILE),
            &collaboration_hint,
        )?;
        let registration_roles = runtime_registration_roles(
            &runtime_roles,
            &registered_subagent_roles,
            subagent_model,
            subagent_reasoning_effort,
        )?;
        let runtime_agents = prepare_runtime_agent_files(
            &constraints_dir,
            &registration_roles,
            fastctx_instructions.as_deref(),
        )?;
        (Some(collaboration_hint), runtime_agents)
    } else {
        (None, Vec::new())
    };
    apply_isolated_prompt_sources(
        &mut effective_document,
        fastctx_instructions.as_deref(),
        collaboration_hint.as_deref(),
    )?;
    let original_document = snapshot.document();
    for path in [
        &["developer_instructions"][..],
        &[
            "features",
            "multi_agent_v2",
            "subagent_developer_instructions",
        ][..],
    ] {
        if document_item_at(original_document, path).is_some()
            && document_item_at(&effective_document, path).is_none()
        {
            if path.len() == 1 {
                effective_document["developer_instructions"] = value("");
            } else {
                effective_document["features"]["multi_agent_v2"]["subagent_developer_instructions"] =
                    value("");
            }
        }
    }

    let runtime_hooks_enabled = subagent_optimization || fastctx_namespace.is_some() || scope_guard;
    let subagent_hook_commands = subagent_optimization
        .then(crate::subagent_gate::hook_commands)
        .transpose()?;
    let combined_hook_commands = (subagent_optimization && fastctx_namespace.is_some())
        .then(|| {
            crate::subagent_gate::hook_commands_for(crate::subagent_gate::COMBINED_HOOK_ARGUMENT)
        })
        .transpose()?;
    let fastctx_hook_commands = (fastctx_namespace.is_some() && !subagent_optimization)
        .then(|| crate::subagent_gate::hook_commands_for(crate::fastctx_route_gate::HOOK_ARGUMENT))
        .transpose()?;
    let hook_overrides = if runtime_hooks_enabled {
        let scope_guard_commands = scope_guard
            .then(|| crate::subagent_gate::hook_commands_for(crate::scope_guard::HOOK_ARGUMENT))
            .transpose()?;
        build_runtime_hooks_overrides(
            subagent_hook_commands.as_ref(),
            fastctx_hook_commands.as_ref(),
            combined_hook_commands.as_ref(),
            scope_guard_commands.as_ref(),
        )
    } else {
        Vec::new()
    };
    let runtime_config_overrides = build_isolated_runtime_overrides(
        &effective_document,
        &runtime_agents,
        model_catalog_path,
        fastctx_namespace,
        &hook_overrides,
    )?;

    create_private_dir_all(backup_root)?;
    prune_stale_backup_dirs(backup_root, marker);
    let backup_dir = backup_root.join(format!("{}-{}", timestamp_millis(), std::process::id()));
    create_private_dir_all(&backup_dir)?;
    let runtime_agent_hashes = runtime_agent_hashes(&runtime_agents);

    let state = RuntimeConfigLease {
        launch_id: crate::uuid::Uuid::new_v4().to_string(),
        backup_dir: backup_dir.clone(),
        local_router_applied: false,
        fastctx_command: fastctx_command.map(Path::to_path_buf),
        subagent_optimization_applied: subagent_optimization,
        subagent_model: subagent_model.to_string(),
        subagent_reasoning_effort: subagent_reasoning_effort.to_string(),
        subagent_roles: runtime_roles,
        registered_subagent_roles,
        runtime_home: home.to_path_buf(),
        runtime_agent_schema_version: if subagent_optimization {
            RUNTIME_AGENT_SCHEMA_VERSION
        } else {
            0
        },
        runtime_agent_hashes,
        runtime_hooks_applied: false,
        original_hooks_file_exists: false,
    };
    if let Err(error) = write_lease(marker, &state) {
        let _ = fs::remove_dir_all(&backup_dir);
        return Err(error);
    }

    let inputs_unchanged = codex_config_matches(&config_path, original_config)?;
    if !inputs_unchanged {
        discard_runtime_lease(home, marker, &backup_dir).with_context(|| {
            "Codex 配置在 Codey 保存隔离约束快照后发生变化；取消启动时清理租约失败，恢复备份已保留"
        })?;
        bail!("Codex 配置在 Codey 保存隔离约束快照后发生变化；已取消本次启动");
    }

    let policy_result = if subagent_optimization {
        crate::subagent_gate::commit_runtime_subagent_policy(
            home,
            &state.subagent_roles,
            &state.runtime_agent_hashes,
            &subagent_catalog,
        )
    } else {
        crate::subagent_gate::clear_runtime_subagent_policy(home)
    };
    if let Err(policy_error) = policy_result {
        match rollback_isolated_runtime_config(home, marker, &state) {
            Ok(()) => {
                let _ = fs::remove_dir_all(&backup_dir);
                return Err(policy_error)
                    .context("提交 Codey 子代理运行时策略失败，已回滚隔离运行配置");
            }
            Err(rollback_error) => {
                anyhow::bail!(
                    "提交 Codey 子代理运行时策略失败：{policy_error:#}；清理隔离运行配置也失败：{rollback_error:#}"
                );
            }
        }
    }

    Ok(AppliedRuntimeRouterConfig {
        runtime_config_overrides,
        fast_context_tools_active: fastctx_command.is_some(),
    })
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn apply_isolated_test_runtime_config(
    home: &Path,
    use_official_catalog: bool,
    fastctx_command: Option<&Path>,
    subagent_optimization: bool,
    subagent_model: &str,
    subagent_reasoning_effort: &str,
    subagent_roles: Option<&BTreeMap<String, SubagentRoleConfig>>,
    marker: &Path,
    backup_root: &Path,
) -> Result<AppliedRuntimeRouterConfig> {
    let catalog_path = marker
        .with_file_name("model-catalogs")
        .join(crate::model_catalog_store::DERIVED_CATALOG_FILE_NAME);
    apply_isolated_runtime_router_config(
        home,
        RouterApplyOptions {
            model_catalog_path: use_official_catalog.then_some(catalog_path.as_path()),
            default_model: None,
            fastctx_command,
            subagent_optimization,
            subagent_model,
            subagent_reasoning_effort,
            subagent_roles,
            subagent_catalog: Default::default(),
            scope_guard: false,
            marker,
            backup_root,
        },
    )
}

fn rebuild_constraint_file(path: &Path, contents: &str) -> Result<()> {
    if read_optional(path)?.is_some_and(|existing| existing == contents.as_bytes()) {
        return Ok(());
    }
    write_private_file(path, contents.as_bytes())
}

pub(crate) fn runtime_subagent_roles(
    configured: Option<&BTreeMap<String, SubagentRoleConfig>>,
    legacy_model: &str,
    legacy_reasoning_effort: &str,
) -> BTreeMap<String, SubagentRoleConfig> {
    let fallback = configured
        .and_then(|roles| roles.get(SUBAGENT_ROLE_DEFAULT))
        .cloned()
        .unwrap_or_else(|| SubagentRoleConfig::new(legacy_model, legacy_reasoning_effort));
    SUBAGENT_ROLE_IDS
        .into_iter()
        .filter_map(|role| {
            let selection = configured
                .and_then(|roles| roles.get(role))
                .cloned()
                .unwrap_or_else(|| fallback.clone());
            selection.enabled.then(|| (role.to_string(), selection))
        })
        .collect()
}

fn runtime_registration_roles(
    enabled_roles: &BTreeMap<String, SubagentRoleConfig>,
    registered_roles: &[String],
    legacy_model: &str,
    legacy_reasoning_effort: &str,
) -> Result<BTreeMap<String, SubagentRoleConfig>> {
    // 旧版 Codex 实例仍注册旧角色名，需要重启后重新注册。
    let registered_retired_role = registered_roles
        .iter()
        .any(|role| !SUBAGENT_ROLE_IDS.contains(&role.as_str()));
    if registered_retired_role
        || enabled_roles
            .keys()
            .any(|role| !registered_roles.contains(role))
    {
        return Err(SubagentRoleRegistrationChanged.into());
    }
    let fallback = enabled_roles
        .get(SUBAGENT_ROLE_DEFAULT)
        .or_else(|| enabled_roles.values().next())
        .cloned()
        .unwrap_or_else(|| SubagentRoleConfig::new(legacy_model, legacy_reasoning_effort));
    Ok(registered_roles
        .iter()
        .map(|role| {
            let selection = enabled_roles.get(role).unwrap_or(&fallback).clone();
            (role.clone(), selection)
        })
        .collect())
}

fn registered_roles_for_lease(state: &RuntimeConfigLease) -> Vec<String> {
    if state.registered_subagent_roles.is_empty() {
        // 旧租约只注册当时启用的角色，不能把新增文件视为已在 Codex 注册。
        state.subagent_roles.keys().cloned().collect()
    } else {
        state.registered_subagent_roles.clone()
    }
}

fn prepare_runtime_agent_files(
    constraints_dir: &Path,
    roles: &BTreeMap<String, SubagentRoleConfig>,
    fastctx_instructions: Option<&str>,
) -> Result<Vec<RuntimeAgentRegistration>> {
    let plans = plan_runtime_agent_files(constraints_dir, roles, fastctx_instructions)?;
    write_runtime_agent_files(constraints_dir, plans)
}

fn write_runtime_agent_files(
    constraints_dir: &Path,
    plans: Vec<RuntimeAgentPlan>,
) -> Result<Vec<RuntimeAgentRegistration>> {
    for plan in &plans {
        let role = &plan.registration.role;
        let source_path = runtime_agent_source_path(constraints_dir, role);
        let default_source = subagent_source_config(role)
            .with_context(|| format!("缺少 Codey 子代理约束模板：{role}"))?;
        if let Some(parent) = source_path.parent() {
            create_private_dir_all(parent)?;
        }
        rebuild_constraint_file(&source_path, default_source)?;
    }
    let mut registrations = Vec::with_capacity(plans.len());
    for plan in plans {
        if let Some(parent) = plan.registration.config_file.parent() {
            create_private_dir_all(parent)?;
        }
        atomic_write(&plan.registration.config_file, &plan.contents)?;
        registrations.push(plan.registration);
    }
    remove_unplanned_runtime_agent_files(constraints_dir, &registrations)?;
    Ok(registrations)
}

fn remove_unplanned_runtime_agent_files(
    constraints_dir: &Path,
    registrations: &[RuntimeAgentRegistration],
) -> Result<()> {
    let active_roles = registrations
        .iter()
        .map(|registration| registration.role.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for role in crate::config::owned_subagent_role_ids() {
        if active_roles.contains(role) {
            continue;
        }
        let mut paths = vec![runtime_agent_path(constraints_dir, role)];
        if !SUBAGENT_ROLE_IDS.contains(&role) {
            // 旧角色还会留下生成的源模板。
            paths.push(
                constraints_dir
                    .join(CODEY_SUBAGENT_SOURCES_DIR)
                    .join(format!("{role}.toml")),
            );
        }
        for path in paths {
            remove_runtime_agent_file(&path)?;
        }
    }
    Ok(())
}

fn remove_runtime_agent_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "清理已停用的 Codey 子代理运行时文件失败：{}",
                path.display()
            )
        }),
    }
}

pub(crate) fn plan_runtime_agent_files(
    constraints_dir: &Path,
    roles: &BTreeMap<String, SubagentRoleConfig>,
    fastctx_instructions: Option<&str>,
) -> Result<Vec<RuntimeAgentPlan>> {
    let mut plans = Vec::with_capacity(roles.len());
    for role in SUBAGENT_ROLE_IDS {
        let Some(selection) = roles.get(role) else {
            continue;
        };
        let default_source = subagent_source_config(role)
            .with_context(|| format!("缺少 Codey 子代理约束模板：{role}"))?;
        let source_path = runtime_agent_source_path(constraints_dir, role);
        let runtime_path = runtime_agent_path(constraints_dir, role);
        let (contents, description) =
            render_runtime_agent(default_source, role, selection, fastctx_instructions)?;
        let content_sha256 = crate::fs_util::sha256_hex(&contents);
        plans.push(RuntimeAgentPlan {
            registration: RuntimeAgentRegistration {
                role: role.to_string(),
                description,
                config_file: runtime_path,
                content_sha256,
            },
            contents,
            source_path: Some(source_path),
        });
    }
    Ok(plans)
}

fn runtime_agent_source_path(constraints_dir: &Path, role: &str) -> PathBuf {
    if role == SUBAGENT_ROLE_DEFAULT {
        constraints_dir.join(CODEY_SUBAGENT_SOURCE_FILE)
    } else {
        constraints_dir
            .join(CODEY_SUBAGENT_SOURCES_DIR)
            .join(format!("{role}.toml"))
    }
}

fn runtime_agent_path(constraints_dir: &Path, role: &str) -> PathBuf {
    if role == SUBAGENT_ROLE_DEFAULT {
        constraints_dir.join(CODEY_RUNTIME_DEFAULT_AGENT_FILE)
    } else {
        constraints_dir
            .join(CODEY_RUNTIME_AGENTS_DIR)
            .join(format!("{role}.toml"))
    }
}

fn render_runtime_agent(
    source: &str,
    role: &str,
    selection: &SubagentRoleConfig,
    fastctx_instructions: Option<&str>,
) -> Result<(Vec<u8>, String)> {
    let mut document = parse_document(source).context("解析 Codey 子代理约束文件失败")?;
    let model = selection.model.trim();
    anyhow::ensure!(!model.is_empty(), "子代理任务类型 {role} 的模型不能为空");
    let reasoning_effort = selection.reasoning_effort.trim().to_ascii_lowercase();
    anyhow::ensure!(
        SUBAGENT_REASONING_EFFORTS.contains(&reasoning_effort.as_str()),
        "子代理任务类型 {role} 的思考深度无效：{reasoning_effort}"
    );
    let description = document
        .get("description")
        .and_then(Item::as_str)
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .with_context(|| format!("Codey 子代理约束文件缺少非空 description：{role}"))?
        .to_string();
    remove_guidance_from_table(
        document.as_table_mut(),
        "developer_instructions",
        remove_codey_fastctx_guidance,
    );
    if let Some(instructions) = fastctx_instructions {
        append_table_constraint_text(
            document.as_table_mut(),
            "developer_instructions",
            instructions,
            "developer_instructions",
        )?;
    }
    append_table_constraint_text(
        document.as_table_mut(),
        "developer_instructions",
        SUBAGENT_TASK_BOUNDARY_GUARD,
        "developer_instructions",
    )?;
    document["name"] = value(role);
    document["model"] = value(model);
    document["model_reasoning_effort"] = value(&reasoning_effort);
    let rendered = document_string(&document)?;
    Ok((rendered.into_bytes(), description))
}

fn runtime_agent_hashes(registrations: &[RuntimeAgentRegistration]) -> BTreeMap<String, String> {
    registrations
        .iter()
        .map(|registration| {
            (
                registration.role.clone(),
                registration.content_sha256.clone(),
            )
        })
        .collect()
}

fn apply_isolated_prompt_sources(
    document: &mut DocumentMut,
    fastctx_instructions: Option<&str>,
    collaboration_hint: Option<&str>,
) -> Result<()> {
    remove_guidance_from_table(
        document.as_table_mut(),
        "developer_instructions",
        remove_codey_fastctx_guidance,
    );
    remove_guidance_from_table(
        document.as_table_mut(),
        "developer_instructions",
        remove_subagent_guidance,
    );
    if let Some(instructions) = fastctx_instructions {
        append_table_constraint_text(
            document.as_table_mut(),
            "developer_instructions",
            instructions,
            "developer_instructions",
        )?;
    }

    let Some(multi_agent) = document
        .get_mut("features")
        .and_then(Item::as_table_like_mut)
        .and_then(|features| features.get_mut("multi_agent_v2"))
        .and_then(Item::as_table_like_mut)
    else {
        return Ok(());
    };
    remove_guidance_from_table(
        multi_agent,
        "subagent_developer_instructions",
        remove_codey_fastctx_guidance,
    );
    remove_guidance_from_table(
        multi_agent,
        "subagent_developer_instructions",
        remove_subagent_guidance,
    );
    if let Some(instructions) = fastctx_instructions {
        append_table_constraint_text(
            multi_agent,
            "subagent_developer_instructions",
            instructions,
            "features.multi_agent_v2.subagent_developer_instructions",
        )?;
    }
    if let Some(collaboration_hint) = collaboration_hint {
        let existing = multi_agent
            .get("root_agent_usage_hint_text")
            .and_then(Item::as_str)
            .unwrap_or_default();
        let cleaned = ROOT_AGENT_COLLABORATION_USAGE_HINT_VERSIONS
            .iter()
            .fold(existing.to_string(), |current, guidance| {
                remove_constraint_text(&current, guidance)
            });
        multi_agent.insert(
            "root_agent_usage_hint_text",
            value(append_constraint_text(&cleaned, collaboration_hint)),
        );
    }
    Ok(())
}

fn append_table_constraint_text(
    table: &mut dyn toml_edit::TableLike,
    key: &str,
    addition: &str,
    qualified_key: &str,
) -> Result<()> {
    let existing = table
        .get(key)
        .map(|item| {
            item.as_str()
                .ok_or_else(|| anyhow::anyhow!("{qualified_key} 必须是字符串"))
        })
        .transpose()?
        .unwrap_or_default();
    let combined = append_constraint_text(existing, addition);
    if combined.trim().is_empty() {
        table.remove(key);
    } else {
        table.insert(key, value(combined));
    }
    Ok(())
}

fn remove_constraint_text(existing: &str, constraint: &str) -> String {
    let constraint = constraint.trim();
    if constraint.is_empty() {
        return existing.to_string();
    }
    let mut current = existing.to_string();
    while let Some(index) = current.find(constraint) {
        let mut start = index;
        if current[..start].ends_with("\n\n") {
            start -= 2;
        }
        let mut end = index + constraint.len();
        if current[end..].starts_with("\n\n") {
            end += 2;
        }
        current.replace_range(start..end, "");
    }
    current.trim().to_string()
}

fn discard_runtime_lease(home: &Path, marker: &Path, backup_dir: &Path) -> Result<()> {
    // A cancelled startup must not leave either half of the runtime policy
    // journal behind. Clear it before dropping the lease so a cleanup failure
    // preserves the recovery metadata for the next startup.
    crate::subagent_gate::clear_runtime_subagent_policy(home)?;
    remove_optional(marker)?;
    let _ = fs::remove_dir_all(backup_dir);
    Ok(())
}

fn rollback_isolated_runtime_config(
    home: &Path,
    marker: &Path,
    state: &RuntimeConfigLease,
) -> Result<()> {
    restore_runtime_hooks_file(home, state)?;
    crate::subagent_gate::clear_runtime_subagent_policy(home)?;
    remove_optional(marker)
}

fn restore_optional_bytes(path: &Path, original: Option<&[u8]>) -> Result<()> {
    match original {
        Some(bytes) => atomic_write(path, bytes),
        None => remove_optional(path),
    }
}

fn write_lease(path: &Path, state: &RuntimeConfigLease) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    atomic_write(path, &serde_json::to_vec_pretty(state)?)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeSubagentRepairReason {
    Lease,
    GeneratedRoleFiles,
    RuntimeAttestationPolicy,
}

impl RuntimeSubagentRepairReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Lease => "lease",
            Self::GeneratedRoleFiles => "generated_role_files",
            Self::RuntimeAttestationPolicy => "runtime_attestation_policy",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RuntimeSubagentReconcileReport {
    pub repaired: bool,
    pub reasons: Vec<RuntimeSubagentRepairReason>,
}

#[derive(Debug)]
pub(crate) struct SubagentRoleRegistrationChanged;

impl std::fmt::Display for SubagentRoleRegistrationChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("当前 Codex 尚未注册新增的子代理角色，请重启一次以启用动态角色配置")
    }
}

impl std::error::Error for SubagentRoleRegistrationChanged {}

/// 核对 Codey 生成的角色文件、租约哈希和子代理运行时策略。
/// 用户 Codex 文件不在修复范围内。
pub(crate) fn reconcile_runtime_subagent_roles(
    config: &CodeyConfig,
) -> Result<RuntimeSubagentReconcileReport> {
    let marker = lease_marker_path();
    let _runtime_config_lock = RuntimeConfigLock::acquire(&marker)?;
    reconcile_runtime_subagent_roles_at(config, &marker)
}

fn reconcile_runtime_subagent_roles_at(
    config: &CodeyConfig,
    marker: &Path,
) -> Result<RuntimeSubagentReconcileReport> {
    anyhow::ensure!(
        config.subagent_optimization,
        "当前 Codey 配置未启用子代理协作优化"
    );
    let state = fs::read(marker)
        .with_context(|| format!("读取 Codey Codex lease 失败：{}", marker.display()))
        .and_then(|contents| {
            serde_json::from_slice::<RuntimeConfigLease>(&contents)
                .with_context(|| format!("解析 Codey Codex lease 失败：{}", marker.display()))
        })?;
    anyhow::ensure!(
        state.subagent_optimization_applied,
        "当前 Codex 运行时未注册 Codey 子代理任务类型，需要重启 Codex"
    );

    let runtime_roles = runtime_subagent_roles(
        Some(&config.subagent_roles),
        &config.subagent_model,
        &config.subagent_reasoning_effort,
    );
    let registration_roles = runtime_registration_roles(
        &runtime_roles,
        &registered_roles_for_lease(&state),
        &config.subagent_model,
        &config.subagent_reasoning_effort,
    )?;
    let constraints_dir = marker.with_file_name(CODEY_CONSTRAINTS_DIR);
    let fastctx_instructions = state
        .fastctx_command
        .as_ref()
        .map(|_| CODEY_FASTCTX_GUIDANCE);
    let plans =
        plan_runtime_agent_files(&constraints_dir, &registration_roles, fastctx_instructions)
            .context("预检 Codey 子代理运行时配置失败；未写入运行时配置")?;
    let expected_hashes = runtime_agent_plan_hashes(&plans);
    let runtime_home = runtime_home_for_lease(&state);
    let lease_matches = state.subagent_model == config.subagent_model
        && state.subagent_reasoning_effort == config.subagent_reasoning_effort
        && state.subagent_roles == runtime_roles
        && !state.runtime_home.as_os_str().is_empty()
        && state.runtime_agent_schema_version == RUNTIME_AGENT_SCHEMA_VERSION
        && state.runtime_agent_hashes == expected_hashes;
    let guidance_matches = if let Some(guidance) = fastctx_instructions {
        read_optional(&constraints_dir.join(CODEY_FASTCTX_INSTRUCTIONS_FILE))?.as_deref()
            == Some(guidance.as_bytes())
    } else {
        true
    };
    let generated_files_match = guidance_matches && runtime_agent_files_match(&plans)?;
    let catalog = crate::subagent_policy::catalog_snapshot_for_config(config);
    let runtime_policy_matches = crate::subagent_gate::runtime_subagent_policy_matches(
        &runtime_home,
        &runtime_roles,
        &expected_hashes,
        &catalog,
    )?;
    let mut reasons = Vec::new();
    if !lease_matches {
        reasons.push(RuntimeSubagentRepairReason::Lease);
    }
    if !generated_files_match {
        reasons.push(RuntimeSubagentRepairReason::GeneratedRoleFiles);
    }
    if !runtime_policy_matches {
        reasons.push(RuntimeSubagentRepairReason::RuntimeAttestationPolicy);
    }
    if reasons.is_empty() {
        return Ok(RuntimeSubagentReconcileReport::default());
    }

    refresh_runtime_subagent_roles_at(config, marker)?;
    Ok(RuntimeSubagentReconcileReport {
        repaired: true,
        reasons,
    })
}

#[cfg(test)]
pub(crate) fn prepare_subagent_apply_test(
    home: &Path,
    marker: &Path,
    config: &CodeyConfig,
) -> Result<()> {
    apply_isolated_test_runtime_config(
        home,
        false,
        None,
        true,
        &config.subagent_model,
        &config.subagent_reasoning_effort,
        Some(&config.subagent_roles),
        marker,
        &marker.with_file_name("codex-backups"),
    )?;
    Ok(())
}

#[cfg(test)]
pub(crate) fn reconcile_subagent_apply_test(
    config: &CodeyConfig,
    marker: &Path,
) -> Result<RuntimeSubagentReconcileReport> {
    let _runtime_config_lock = RuntimeConfigLock::acquire(marker)?;
    reconcile_runtime_subagent_roles_at(config, marker)
}

fn runtime_agent_files_match(plans: &[RuntimeAgentPlan]) -> Result<bool> {
    for plan in plans {
        let contents = match fs::read(&plan.registration.config_file) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "读取 Codey 子代理运行时文件失败：{}",
                        plan.registration.config_file.display()
                    )
                });
            }
        };
        if contents != plan.contents
            || crate::fs_util::sha256_hex(&contents) != plan.registration.content_sha256
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn runtime_agent_plan_hashes(plans: &[RuntimeAgentPlan]) -> BTreeMap<String, String> {
    plans
        .iter()
        .map(|plan| {
            (
                plan.registration.role.clone(),
                plan.registration.content_sha256.clone(),
            )
        })
        .collect()
}

fn runtime_home_for_lease(state: &RuntimeConfigLease) -> PathBuf {
    if state.runtime_home.as_os_str().is_empty() {
        codex_home().to_path_buf()
    } else {
        state.runtime_home.clone()
    }
}

pub(crate) fn restore_runtime_config_for_router_mode(
    home: &Path,
    repair_router_config: bool,
) -> Result<bool> {
    let marker = lease_marker_path();
    let _runtime_config_lock = RuntimeConfigLock::acquire(&marker)?;
    restore_runtime_config_at(home, &marker, repair_router_config)
}

pub fn restore_runtime_config(home: &Path) -> Result<bool> {
    restore_runtime_config_for_router_mode(home, true)
}

fn restore_runtime_config_at(
    home: &Path,
    marker: &Path,
    repair_router_config: bool,
) -> Result<bool> {
    let state = match fs::read_to_string(marker) {
        Ok(contents) => serde_json::from_str::<RuntimeConfigLease>(&contents)
            .with_context(|| format!("解析 Codey Codex lease 失败：{}", marker.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(false);
        }
        Err(error) => return Err(error.into()),
    };
    let _ = repair_router_config;
    rollback_isolated_runtime_config(home, marker, &state)?;
    Ok(true)
}

fn restore_runtime_hooks_file(home: &Path, state: &RuntimeConfigLease) -> Result<()> {
    // 仅为旧版已写入 hooks.json 的租约保留一次性恢复；新版租约不再写入该文件。
    if !state.runtime_hooks_applied {
        return Ok(());
    }
    let hooks_path = home.join("hooks.json");
    let Some(current) = read_optional(&hooks_path)? else {
        return Ok(());
    };
    let applied = fs::read(state.backup_dir.join(APPLIED_HOOKS_JSON_FILE))
        .context("找不到 Codey 已应用 hooks.json 租约快照")?;
    let original = if state.original_hooks_file_exists {
        Some(
            fs::read(state.backup_dir.join("hooks.json"))
                .context("找不到 Codex 原 hooks.json 租约快照")?,
        )
    } else {
        None
    };
    if current == applied {
        return restore_optional_bytes(&hooks_path, original.as_deref());
    }

    // 用户可能在旧版运行期间编辑文件，此时只移除 Codey 命令组，保留并发编辑。
    let Ok(mut document) = serde_json::from_slice::<serde_json::Value>(&current) else {
        return Ok(());
    };
    let Some(root) = document.as_object_mut() else {
        return Ok(());
    };
    if let Some(hooks) = root
        .get_mut("hooks")
        .and_then(serde_json::Value::as_object_mut)
    {
        for groups in hooks.values_mut() {
            if let Some(groups) = groups.as_array_mut() {
                groups.retain(|group| !json_hook_group_is_codey_owned(group));
            }
        }
        hooks.retain(|_, groups| !groups.as_array().is_some_and(Vec::is_empty));
        if hooks.is_empty() && !state.original_hooks_file_exists {
            root.remove("hooks");
        }
    }
    if !state.original_hooks_file_exists
        && root.get("description").and_then(serde_json::Value::as_str)
            == Some(CODEY_HOOKS_DESCRIPTION)
    {
        root.remove("description");
    }
    if root.is_empty() && !state.original_hooks_file_exists {
        remove_optional(&hooks_path)
    } else {
        let mut rendered = serde_json::to_vec_pretty(&document)?;
        rendered.push(b'\n');
        atomic_write(&hooks_path, &rendered)
    }
}

fn fastctx_table_server_is_codey_owned(server: &Table) -> bool {
    server
        .get("args")
        .and_then(Item::as_array)
        .is_some_and(arguments_have_codey_fastctx_marker)
}

fn ensure_child_table<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    if parent.get(key).is_none() {
        parent.insert(key, Item::Table(Table::new()));
    }
    parent
        .get_mut(key)
        .and_then(Item::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("{key} 必须是 TOML table"))
}

#[cfg(test)]
fn current_model_provider(home: &Path) -> Result<String> {
    crate::codex_provider::current_provider_id_for_config(
        home,
        &crate::config::CodeyConfig::default(),
    )
}

pub(crate) fn fast_context_tools_status(home: &Path) -> Result<FastContextToolsStatus> {
    let config_path = home.join("config.toml");
    let document = read_codex_config_document(&config_path)?;
    Ok(fast_context_tools_status_from_document(&document))
}

#[cfg(test)]
pub fn patch_config(existing: &str, use_official_catalog: bool) -> Result<String> {
    let model_catalog_path = use_official_catalog
        .then(|| Path::new(crate::model_catalog_store::DERIVED_CATALOG_FILE_NAME));
    patch_config_with_fastctx(existing, model_catalog_path, None, None, false)
}

#[cfg(test)]
fn patch_config_with_fastctx(
    existing: &str,
    model_catalog_path: Option<&Path>,
    default_model: Option<&str>,
    fastctx_command: Option<&Path>,
    subagent_optimization: bool,
) -> Result<String> {
    patch_config_with_fastctx_mode(
        existing,
        RouterPatchOptions {
            config_path: Path::new("config.toml"),
            catalog_dir: Path::new("model-catalogs"),
            model_catalog_path,
            default_model,
            fastctx_command,
            subagent_optimization,
            subagent_model: DEFAULT_SUBAGENT_MODEL,
            subagent_reasoning_effort: DEFAULT_SUBAGENT_REASONING_EFFORT,
            scope_guard: false,
        },
    )
}

#[cfg(test)]
fn patch_config_with_fastctx_mode(
    existing: &str,
    options: RouterPatchOptions<'_>,
) -> Result<String> {
    let mut doc = parse_document(existing)?;
    patch_document_with_fastctx_mode(&mut doc, options)?;
    document_string(&doc)
}

struct RouterPatchOptions<'a> {
    config_path: &'a Path,
    catalog_dir: &'a Path,
    model_catalog_path: Option<&'a Path>,
    default_model: Option<&'a str>,
    fastctx_command: Option<&'a Path>,
    subagent_optimization: bool,
    scope_guard: bool,
    subagent_model: &'a str,
    subagent_reasoning_effort: &'a str,
}

fn patch_document_with_fastctx_mode(
    doc: &mut DocumentMut,
    options: RouterPatchOptions<'_>,
) -> Result<()> {
    let RouterPatchOptions {
        config_path,
        catalog_dir,
        model_catalog_path,
        default_model,
        fastctx_command,
        subagent_optimization,
        scope_guard,
        subagent_model,
        subagent_reasoning_effort,
    } = options;
    remove_codey_owned_agent_roles(doc);
    let home = config_path.parent().unwrap_or_else(|| Path::new("."));
    update_model_catalog_reference(doc, home, catalog_dir, model_catalog_path);
    set_model_selection(doc, default_model);
    enable_desktop_reasoning_efforts(doc)?;
    ensure_default_service_tier(doc);
    let fastctx_namespace = if let Some(command) = fastctx_command {
        enable_fast_context_tools(doc, command)?
    } else {
        disable_fast_context_tools(doc);
        None
    };
    if subagent_optimization {
        enable_subagent_optimization(
            doc,
            subagent_model,
            subagent_reasoning_effort,
            fastctx_namespace.as_deref(),
        )?;
    }
    if fastctx_namespace.is_some() || scope_guard {
        // Hook 定义与信任项由单条运行期覆盖提供，此处只启用功能开关。
        enable_hooks_feature(doc)?;
    }
    Ok(())
}

fn remove_codey_owned_agent_roles(doc: &mut DocumentMut) {
    let Some(agents) = doc.get_mut("agents").and_then(Item::as_table_like_mut) else {
        return;
    };
    for role in crate::config::owned_subagent_role_ids() {
        let owned_default = agents
            .get(role)
            .and_then(Item::as_table_like)
            .and_then(|table| table.get("config_file"))
            .and_then(Item::as_str)
            .is_some_and(|path| {
                let normalized = path.replace('\\', "/");
                normalized.contains("/codex-constraints/runtime/")
                    || normalized.starts_with("codex-constraints/runtime/")
            });
        if role != SUBAGENT_ROLE_DEFAULT || owned_default {
            agents.remove(role);
        }
    }
}

fn enable_subagent_optimization(
    doc: &mut DocumentMut,
    subagent_model: &str,
    subagent_reasoning_effort: &str,
    fastctx_namespace: Option<&str>,
) -> Result<()> {
    let subagent_model = subagent_model.trim();
    if subagent_model.is_empty() {
        bail!("子代理模型不能为空");
    }
    let subagent_reasoning_effort = subagent_reasoning_effort.trim().to_ascii_lowercase();
    if !SUBAGENT_REASONING_EFFORTS.contains(&subagent_reasoning_effort.as_str()) {
        bail!("子代理思考深度无效：{subagent_reasoning_effort}");
    }
    let inherited_developer_instructions = doc
        .get("developer_instructions")
        .and_then(Item::as_str)
        .unwrap_or_default()
        .to_string();
    let agents = ensure_root_table(doc, "agents")?;
    let legacy_max_threads = agents.remove("max_threads");
    agents.remove("max_depth");
    agents["enabled"] = value(true);
    let has_valid_concurrency = agents
        .get("max_concurrent_threads_per_session")
        .and_then(Item::as_integer)
        .is_some_and(|concurrency| concurrency > 0);
    if !has_valid_concurrency {
        agents["max_concurrent_threads_per_session"] = legacy_max_threads
            .filter(|legacy| {
                legacy
                    .as_integer()
                    .is_some_and(|concurrency| concurrency > 0)
            })
            .unwrap_or_else(|| value(DEFAULT_SUBAGENT_MAX_CONCURRENCY));
    }
    agents["default_subagent_model"] = value(subagent_model);
    agents["default_subagent_reasoning_effort"] = value(subagent_reasoning_effort);
    let features = ensure_root_table(doc, "features")?;
    if features.get("multi_agent_v2").is_none() {
        features["multi_agent_v2"] = Item::Table(Table::new());
    }
    let multi_agent = features["multi_agent_v2"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("features.multi_agent_v2 必须是 TOML table"))?;
    // Keep the v2 flag for current runtime compatibility; the public subagent
    // settings now live under [agents].
    multi_agent["enabled"] = value(true);
    multi_agent["wait_agent_enabled"] = value(true);
    multi_agent["hide_spawn_agent_metadata"] = value(true);
    multi_agent["expose_spawn_agent_model_overrides"] = value(false);
    multi_agent["tool_namespace"] = value("agents");
    for migrated_key in [
        "max_concurrent_threads_per_session",
        "default_subagent_model",
        "default_subagent_reasoning_effort",
    ] {
        multi_agent.remove(migrated_key);
    }
    multi_agent["min_wait_timeout_ms"] = value(10_000);
    // 子代理完成或用户输入会立即结束等待，较长上限可减少空闲轮询。
    multi_agent["default_wait_timeout_ms"] = value(120_000);
    multi_agent["max_wait_timeout_ms"] = value(120_000);
    let existing_root_usage_hint = multi_agent
        .get("root_agent_usage_hint_text")
        .map(|item| {
            item.as_str().ok_or_else(|| {
                anyhow::anyhow!("features.multi_agent_v2.root_agent_usage_hint_text 必须是字符串")
            })
        })
        .transpose()?
        .unwrap_or_default();
    multi_agent["root_agent_usage_hint_text"] = value(append_root_agent_collaboration_usage_hint(
        existing_root_usage_hint,
    ));
    multi_agent["multi_agent_mode_hint_text"] = value(ROOT_AGENT_MULTI_AGENT_MODE_HINT);
    if let Some(namespace) = fastctx_namespace {
        if multi_agent.get("subagent_developer_instructions").is_none() {
            multi_agent["subagent_developer_instructions"] =
                value(inherited_developer_instructions);
        }
        apply_fastctx_guidance_to_table(
            multi_agent,
            "subagent_developer_instructions",
            namespace,
            "features.multi_agent_v2.subagent_developer_instructions",
        )?;
    }
    features["hooks"] = value(true);
    Ok(())
}

#[derive(Clone, Copy)]
struct CodeyHookSpec {
    toml_event: &'static str,
    event_key: &'static str,
    matcher: Option<&'static str>,
    timeout_seconds: u64,
}

const SUBAGENT_GATE_HOOKS: [CodeyHookSpec; 7] = [
    CodeyHookSpec {
        toml_event: "PreToolUse",
        event_key: "pre_tool_use",
        matcher: Some("*"),
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "PostToolUse",
        event_key: "post_tool_use",
        matcher: Some(crate::subagent_orchestrator::POST_TOOL_HOOK_MATCHER),
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "UserPromptSubmit",
        event_key: "user_prompt_submit",
        matcher: None,
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "SubagentStart",
        event_key: "subagent_start",
        matcher: None,
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "SubagentStop",
        event_key: "subagent_stop",
        matcher: None,
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "Stop",
        event_key: "stop",
        matcher: None,
        timeout_seconds: crate::subagent_gate::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "SessionEnd",
        event_key: "session_end",
        matcher: None,
        timeout_seconds: crate::subagent_gate::SESSION_END_HOOK_TIMEOUT_SECONDS,
    },
];

const FASTCTX_ROUTE_HOOKS: [CodeyHookSpec; 1] = [CodeyHookSpec {
    toml_event: "PreToolUse",
    event_key: "pre_tool_use",
    matcher: Some(crate::fastctx_route_gate::HOOK_MATCHER),
    timeout_seconds: crate::fastctx_route_gate::HOOK_TIMEOUT_SECONDS,
}];

const SCOPE_GUARD_HOOKS: [CodeyHookSpec; 2] = [
    CodeyHookSpec {
        toml_event: "SessionStart",
        event_key: "session_start",
        matcher: Some(crate::scope_guard::SESSION_START_MATCHER),
        timeout_seconds: crate::scope_guard::HOOK_TIMEOUT_SECONDS,
    },
    CodeyHookSpec {
        toml_event: "SubagentStart",
        event_key: "subagent_start",
        matcher: None,
        timeout_seconds: crate::scope_guard::HOOK_TIMEOUT_SECONDS,
    },
];

fn build_runtime_hooks_overrides(
    subagent_commands: Option<&crate::subagent_gate::HookCommands>,
    fastctx_commands: Option<&crate::subagent_gate::HookCommands>,
    combined_commands: Option<&crate::subagent_gate::HookCommands>,
    scope_guard_commands: Option<&crate::subagent_gate::HookCommands>,
) -> Vec<String> {
    let mut overrides = Vec::new();
    let hooks = build_runtime_hooks_value(
        subagent_commands,
        fastctx_commands,
        combined_commands,
        scope_guard_commands,
        cfg!(windows),
    );
    push_runtime_override_value(&mut overrides, "hooks", &hooks);
    overrides
}

fn build_runtime_hooks_value(
    subagent_commands: Option<&crate::subagent_gate::HookCommands>,
    fastctx_commands: Option<&crate::subagent_gate::HookCommands>,
    combined_commands: Option<&crate::subagent_gate::HookCommands>,
    scope_guard_commands: Option<&crate::subagent_gate::HookCommands>,
    windows: bool,
) -> Value {
    let mut hook_plans = Vec::with_capacity(3);
    if let Some(subagent_commands) = subagent_commands {
        if let Some(combined_commands) = combined_commands {
            hook_plans.push((&SUBAGENT_GATE_HOOKS[..1], combined_commands));
            hook_plans.push((&SUBAGENT_GATE_HOOKS[1..], subagent_commands));
        } else {
            hook_plans.push((&SUBAGENT_GATE_HOOKS[..], subagent_commands));
        }
    }
    if let Some(fastctx_commands) = fastctx_commands {
        hook_plans.push((&FASTCTX_ROUTE_HOOKS[..], fastctx_commands));
    }
    if let Some(scope_guard_commands) = scope_guard_commands {
        hook_plans.push((&SCOPE_GUARD_HOOKS[..], scope_guard_commands));
    }
    let mut hooks = InlineTable::new();
    let mut state = InlineTable::new();
    for (specs, commands) in hook_plans {
        let command = if windows {
            commands.command_windows.as_str()
        } else {
            commands.command.as_str()
        };
        for &spec in specs {
            append_runtime_hook(&mut hooks, &mut state, spec, command);
        }
    }
    hooks.insert("state", Value::InlineTable(state));
    Value::InlineTable(hooks)
}

fn append_runtime_hook(
    hooks: &mut InlineTable,
    state: &mut InlineTable,
    spec: CodeyHookSpec,
    command: &str,
) {
    let mut handler = InlineTable::new();
    handler.insert("type", Value::from("command"));
    handler.insert("command", Value::from(command));
    handler.insert("timeout", Value::from(spec.timeout_seconds as i64));
    let mut handlers = Array::new();
    handlers.push(Value::InlineTable(handler));
    let mut group = InlineTable::new();
    if let Some(matcher) = spec.matcher {
        group.insert("matcher", Value::from(matcher));
    }
    group.insert("hooks", Value::Array(handlers));
    let groups = hooks
        .entry(spec.toml_event)
        .or_insert(Value::Array(Array::new()));
    let groups = groups.as_array_mut().expect("Codey Hook 事件必须是数组");
    let group_index = groups.len();
    groups.push(Value::InlineTable(group));
    let trusted_hash = crate::subagent_gate::hook_trust_hash(
        spec.event_key,
        spec.matcher,
        command,
        spec.timeout_seconds,
    );
    let mut trust = InlineTable::new();
    trust.insert("trusted_hash", Value::from(trusted_hash));
    state.insert(
        format!(
            "/<session-flags>/config.toml:{}:{group_index}:0",
            spec.event_key
        ),
        Value::InlineTable(trust),
    );
}

fn json_hook_group_is_codey_owned(group: &serde_json::Value) -> bool {
    group
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|handlers| {
            handlers.iter().any(|handler| {
                ["command", "commandWindows", "command_windows"]
                    .into_iter()
                    .filter_map(|key| handler.get(key).and_then(serde_json::Value::as_str))
                    .any(hook_command_is_codey_owned)
            })
        })
}

#[allow(clippy::too_many_arguments)]
fn build_isolated_runtime_overrides(
    effective: &DocumentMut,
    runtime_agents: &[RuntimeAgentRegistration],
    model_catalog_path: Option<&Path>,
    fastctx_namespace: Option<&str>,
    hook_overrides: &[String],
) -> Result<Vec<String>> {
    let mut overrides = Vec::new();
    push_required_document_override(
        &mut overrides,
        effective,
        &["desktop", "enabled-reasoning-efforts"],
        "desktop.enabled-reasoning-efforts",
    )?;
    push_required_document_override(&mut overrides, effective, &["service_tier"], "service_tier")?;

    push_document_override(&mut overrides, effective, &["model"], "model")?;

    if model_catalog_path.is_some() {
        push_document_override(
            &mut overrides,
            effective,
            &["model_catalog_json"],
            "model_catalog_json",
        )?;
    }

    if fastctx_namespace.is_some() {
        for (path, key) in [
            (
                &["mcp_servers", CODEY_FASTCTX_SERVER_ID, "command"][..],
                "mcp_servers.codey_fastctx.command",
            ),
            (
                &["mcp_servers", CODEY_FASTCTX_SERVER_ID, "args"][..],
                "mcp_servers.codey_fastctx.args",
            ),
            (
                &[
                    "mcp_servers",
                    CODEY_FASTCTX_SERVER_ID,
                    "startup_timeout_sec",
                ][..],
                "mcp_servers.codey_fastctx.startup_timeout_sec",
            ),
            (
                &["mcp_servers", CODEY_FASTCTX_SERVER_ID, "tool_timeout_sec"][..],
                "mcp_servers.codey_fastctx.tool_timeout_sec",
            ),
            (
                &[
                    "mcp_servers",
                    CODEY_FASTCTX_SERVER_ID,
                    "env",
                    "FASTCTX_TOKEN_BUDGET",
                ][..],
                "mcp_servers.codey_fastctx.env.FASTCTX_TOKEN_BUDGET",
            ),
            (
                &[
                    "mcp_servers",
                    CODEY_FASTCTX_SERVER_ID,
                    "env",
                    "FASTCTX_GREP_TOKEN_BUDGET",
                ][..],
                "mcp_servers.codey_fastctx.env.FASTCTX_GREP_TOKEN_BUDGET",
            ),
            (
                &[
                    "mcp_servers",
                    CODEY_FASTCTX_SERVER_ID,
                    "env",
                    "FASTCTX_GLOB_TOKEN_BUDGET",
                ][..],
                "mcp_servers.codey_fastctx.env.FASTCTX_GLOB_TOKEN_BUDGET",
            ),
            (&["tool_output_token_limit"][..], "tool_output_token_limit"),
        ] {
            push_required_document_override(&mut overrides, effective, path, key)?;
        }
        push_document_override(
            &mut overrides,
            effective,
            &["features", "code_mode", "direct_only_tool_namespaces"],
            "features.code_mode.direct_only_tool_namespaces",
        )?;
    }

    push_document_override(
        &mut overrides,
        effective,
        &["developer_instructions"],
        "developer_instructions",
    )?;
    push_document_override(
        &mut overrides,
        effective,
        &[
            "features",
            "multi_agent_v2",
            "subagent_developer_instructions",
        ],
        "features.multi_agent_v2.subagent_developer_instructions",
    )?;

    if !runtime_agents.is_empty() {
        if fastctx_namespace.is_none() {
            push_document_override(
                &mut overrides,
                effective,
                &["features", "code_mode", "direct_only_tool_namespaces"],
                "features.code_mode.direct_only_tool_namespaces",
            )?;
        }
        for (path, key) in [
            (&["agents", "enabled"][..], "agents.enabled"),
            (
                &["agents", "max_concurrent_threads_per_session"][..],
                "agents.max_concurrent_threads_per_session",
            ),
            (
                &["agents", "default_subagent_model"][..],
                "agents.default_subagent_model",
            ),
            (
                &["agents", "default_subagent_reasoning_effort"][..],
                "agents.default_subagent_reasoning_effort",
            ),
            (
                &["features", "multi_agent_v2", "enabled"][..],
                "features.multi_agent_v2.enabled",
            ),
            (
                &["features", "multi_agent_v2", "wait_agent_enabled"][..],
                "features.multi_agent_v2.wait_agent_enabled",
            ),
            (
                &["features", "multi_agent_v2", "hide_spawn_agent_metadata"][..],
                "features.multi_agent_v2.hide_spawn_agent_metadata",
            ),
            (
                &[
                    "features",
                    "multi_agent_v2",
                    "expose_spawn_agent_model_overrides",
                ][..],
                "features.multi_agent_v2.expose_spawn_agent_model_overrides",
            ),
            (
                &["features", "multi_agent_v2", "tool_namespace"][..],
                "features.multi_agent_v2.tool_namespace",
            ),
            (
                &["features", "multi_agent_v2", "min_wait_timeout_ms"][..],
                "features.multi_agent_v2.min_wait_timeout_ms",
            ),
            (
                &["features", "multi_agent_v2", "default_wait_timeout_ms"][..],
                "features.multi_agent_v2.default_wait_timeout_ms",
            ),
            (
                &["features", "multi_agent_v2", "max_wait_timeout_ms"][..],
                "features.multi_agent_v2.max_wait_timeout_ms",
            ),
            (
                &["features", "multi_agent_v2", "root_agent_usage_hint_text"][..],
                "features.multi_agent_v2.root_agent_usage_hint_text",
            ),
            (
                &["features", "multi_agent_v2", "multi_agent_mode_hint_text"][..],
                "features.multi_agent_v2.multi_agent_mode_hint_text",
            ),
        ] {
            push_required_document_override(&mut overrides, effective, path, key)?;
        }
        for registration in runtime_agents {
            push_runtime_override_value(
                &mut overrides,
                &format!("agents.{}.config_file", registration.role),
                &Value::from(registration.config_file.to_string_lossy().into_owned()),
            );
            push_runtime_override_value(
                &mut overrides,
                &format!("agents.{}.description", registration.role),
                &Value::from(registration.description.as_str()),
            );
        }
    }
    if !hook_overrides.is_empty() {
        push_required_document_override(
            &mut overrides,
            effective,
            &["features", "hooks"],
            "features.hooks",
        )?;
        overrides.extend_from_slice(hook_overrides);
    }
    Ok(overrides)
}

fn document_item_at<'a>(document: &'a DocumentMut, path: &[&str]) -> Option<&'a Item> {
    let (first, rest) = path.split_first()?;
    let mut current = document.get(first)?;
    for segment in rest {
        current = current.as_table_like()?.get(segment)?;
    }
    Some(current)
}

fn push_document_override(
    overrides: &mut Vec<String>,
    document: &DocumentMut,
    path: &[&str],
    key: &str,
) -> Result<()> {
    let Some(item) = document_item_at(document, path) else {
        return Ok(());
    };
    let value = item
        .as_value()
        .ok_or_else(|| anyhow::anyhow!("Codey 运行时覆盖项 {key} 必须是 TOML value"))?;
    push_runtime_override_value(overrides, key, value);
    Ok(())
}

fn push_required_document_override(
    overrides: &mut Vec<String>,
    document: &DocumentMut,
    path: &[&str],
    key: &str,
) -> Result<()> {
    anyhow::ensure!(
        document_item_at(document, path).is_some(),
        "Codey 必需运行时覆盖项缺失：{key}"
    );
    push_document_override(overrides, document, path, key)
}

fn push_runtime_override_value(overrides: &mut Vec<String>, key: &str, value: &Value) {
    let mut value = value.clone();
    value.decor_mut().clear();
    overrides.push(format!("{key}={value}"));
}

fn append_constraint_text(existing: &str, addition: &str) -> String {
    let existing = existing.trim();
    let addition = addition.trim();
    if addition.is_empty() || existing.contains(addition) {
        return existing.to_string();
    }
    if existing.is_empty() {
        addition.to_string()
    } else {
        format!("{existing}\n\n{addition}")
    }
}

fn enable_hooks_feature(doc: &mut DocumentMut) -> Result<()> {
    if doc.get("features").is_none() {
        doc["features"] = Item::Table(Table::new());
    }
    let features = doc
        .get_mut("features")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| anyhow::anyhow!("features 必须是 TOML table 或 inline table"))?;
    features.insert("hooks", value(true));
    Ok(())
}

fn hook_command_is_codey_owned(command: &str) -> bool {
    command.contains(crate::subagent_gate::HOOK_ARGUMENT)
        || command.contains(crate::scope_guard::HOOK_ARGUMENT)
        || command.contains(crate::fastctx_route_gate::HOOK_ARGUMENT)
}

#[allow(dead_code)]
fn remap_hook_state_entries(
    state: &mut Table,
    config_path: &Path,
    event_key: &str,
    index_map: &[Option<usize>],
) {
    let prefix = format!("{}:{event_key}:", config_path.display());
    let keys = state
        .iter()
        .filter(|(key, _)| key.starts_with(&prefix))
        .map(|(key, _)| key.to_string())
        .collect::<Vec<_>>();
    let mut retained = Vec::new();
    for key in keys {
        let Some((group_index, handler_index)) = key[prefix.len()..].split_once(':') else {
            continue;
        };
        let Ok(group_index) = group_index.parse::<usize>() else {
            continue;
        };
        let Some(new_group_index) = index_map.get(group_index) else {
            continue;
        };
        let Some(entry) = state.remove(&key) else {
            continue;
        };
        if let Some(new_group_index) = new_group_index {
            retained.push((format!("{prefix}{new_group_index}:{handler_index}"), entry));
        }
    }
    for (key, entry) in retained {
        state.insert(&key, entry);
    }
}

#[allow(dead_code)]
fn enable_codey_hooks(
    doc: &mut DocumentMut,
    config_path: &Path,
    specs: &[CodeyHookSpec],
    commands: &crate::subagent_gate::HookCommands,
) -> Result<()> {
    let selected_command = if cfg!(windows) {
        commands.command_windows.as_str()
    } else {
        commands.command.as_str()
    };

    for &spec in specs {
        let group_index = {
            let hooks = ensure_root_table(doc, "hooks")?;
            append_codey_hook(hooks, spec, commands)?
        };
        let key = format!(
            "{}:{}:{group_index}:0",
            config_path.display(),
            spec.event_key
        );
        let trusted_hash = crate::subagent_gate::hook_trust_hash(
            spec.event_key,
            spec.matcher,
            selected_command,
            spec.timeout_seconds,
        );
        let hooks = ensure_root_table(doc, "hooks")?;
        let state = ensure_child_table(hooks, "state")?;
        let mut entry = Table::new();
        entry["trusted_hash"] = value(trusted_hash);
        state.insert(&key, Item::Table(entry));
    }
    Ok(())
}

#[allow(dead_code)]
fn append_codey_hook(
    hooks: &mut Table,
    spec: CodeyHookSpec,
    commands: &crate::subagent_gate::HookCommands,
) -> Result<usize> {
    if hooks.get(spec.toml_event).is_none() {
        hooks.insert(spec.toml_event, Item::ArrayOfTables(ArrayOfTables::new()));
    }
    let event = hooks
        .get_mut(spec.toml_event)
        .expect("Codey hook event was initialized");
    match event {
        Item::ArrayOfTables(groups) => {
            if let Some(index) = groups
                .iter()
                .position(|group| table_has_hook_definition(group, spec, commands))
            {
                return Ok(index);
            }
            let index = groups.len();
            let mut group = Table::new();
            if let Some(matcher) = spec.matcher {
                group["matcher"] = value(matcher);
            }
            let mut handlers = ArrayOfTables::new();
            handlers.push(codey_hook_table(spec, commands));
            group["hooks"] = Item::ArrayOfTables(handlers);
            groups.push(group);
            Ok(index)
        }
        Item::Value(Value::Array(groups)) => {
            if let Some(index) = groups
                .iter()
                .position(|group| value_has_hook_definition(group, spec, commands))
            {
                return Ok(index);
            }
            let index = groups.len();
            let mut group = InlineTable::new();
            if let Some(matcher) = spec.matcher {
                group.insert("matcher", Value::from(matcher));
            }
            let mut handlers = Array::new();
            handlers.push(Value::InlineTable(codey_hook_inline_table(spec, commands)));
            group.insert("hooks", Value::Array(handlers));
            groups.push(Value::InlineTable(group));
            Ok(index)
        }
        _ => bail!("hooks.{} 必须是 Hook 配置数组", spec.toml_event),
    }
}

#[allow(dead_code)]
fn table_has_hook_definition(
    group: &Table,
    spec: CodeyHookSpec,
    commands: &crate::subagent_gate::HookCommands,
) -> bool {
    group.get("matcher").and_then(Item::as_str) == spec.matcher
        && group
            .get("hooks")
            .and_then(Item::as_array_of_tables)
            .is_some_and(|handlers| {
                handlers.iter().any(|handler| {
                    handler.get("command").and_then(Item::as_str) == Some(commands.command.as_str())
                        && handler.get("commandWindows").and_then(Item::as_str)
                            == Some(commands.command_windows.as_str())
                        && handler.get("timeout").and_then(Item::as_integer)
                            == i64::try_from(spec.timeout_seconds).ok()
                })
            })
}

#[allow(dead_code)]
fn value_has_hook_definition(
    group: &Value,
    spec: CodeyHookSpec,
    commands: &crate::subagent_gate::HookCommands,
) -> bool {
    let Some(group) = group.as_inline_table() else {
        return false;
    };
    group.get("matcher").and_then(Value::as_str) == spec.matcher
        && group
            .get("hooks")
            .and_then(Value::as_array)
            .is_some_and(|handlers| {
                handlers.iter().any(|handler| {
                    handler.as_inline_table().is_some_and(|handler| {
                        handler.get("command").and_then(Value::as_str)
                            == Some(commands.command.as_str())
                            && handler.get("commandWindows").and_then(Value::as_str)
                                == Some(commands.command_windows.as_str())
                            && handler.get("timeout").and_then(Value::as_integer)
                                == i64::try_from(spec.timeout_seconds).ok()
                    })
                })
            })
}

#[allow(dead_code)]
fn codey_hook_table(spec: CodeyHookSpec, commands: &crate::subagent_gate::HookCommands) -> Table {
    let mut handler = Table::new();
    handler["type"] = value("command");
    handler["command"] = value(&commands.command);
    handler["commandWindows"] = value(&commands.command_windows);
    handler["timeout"] = value(spec.timeout_seconds as i64);
    handler
}

#[allow(dead_code)]
fn codey_hook_inline_table(
    spec: CodeyHookSpec,
    commands: &crate::subagent_gate::HookCommands,
) -> InlineTable {
    let mut handler = InlineTable::new();
    handler.insert("type", Value::from("command"));
    handler.insert("command", Value::from(commands.command.as_str()));
    handler.insert(
        "commandWindows",
        Value::from(commands.command_windows.as_str()),
    );
    handler.insert("timeout", Value::from(spec.timeout_seconds as i64));
    handler
}

fn update_model_catalog_reference(
    document: &mut DocumentMut,
    home: &Path,
    catalog_dir: &Path,
    desired_codey_catalog: Option<&Path>,
) {
    match desired_codey_catalog {
        Some(path) => {
            document["model_catalog_json"] = value(path.to_string_lossy().into_owned());
        }
        None => {
            let existing = document
                .get("model_catalog_json")
                .and_then(Item::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty());
            if existing.is_some_and(|path| {
                crate::model_catalog::is_codey_owned_model_catalog_path(path, home, catalog_dir)
            }) {
                document.as_table_mut().remove("model_catalog_json");
            }
        }
    }
}

fn parse_document(existing: &str) -> Result<DocumentMut> {
    if existing.trim().is_empty() {
        Ok(DocumentMut::new())
    } else {
        existing
            .parse::<DocumentMut>()
            .context("Codex config.toml TOML 解析失败")
    }
}

fn ensure_root_table<'a>(doc: &'a mut DocumentMut, key: &str) -> Result<&'a mut Table> {
    if doc.get(key).is_none() {
        doc[key] = Item::Table(Table::new());
    }
    doc[key]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("{key} 必须是 TOML table"))
}

fn document_string(doc: &DocumentMut) -> Result<String> {
    let mut result = doc.to_string();
    if !result.ends_with('\n') {
        result.push('\n');
    }
    Ok(result)
}

fn enable_desktop_reasoning_efforts(doc: &mut DocumentMut) -> Result<()> {
    if doc.get("desktop").and_then(Item::as_table).is_none() {
        doc["desktop"] = Item::Table(Table::new());
    }
    let desktop = doc["desktop"]
        .as_table_mut()
        .ok_or_else(|| anyhow::anyhow!("desktop 必须是 TOML table"))?;
    let mut efforts = Array::new();
    for effort in [
        "low",
        "medium",
        "high",
        "xhigh",
        "max",
        "ultra",
        "persistent",
    ] {
        efforts.push(effort);
    }
    desktop["enabled-reasoning-efforts"] = value(efforts);
    Ok(())
}

fn ensure_default_service_tier(doc: &mut DocumentMut) {
    if doc.get("service_tier").is_none() {
        doc["service_tier"] = value("default");
    }
}

fn remove_model_selection(doc: &mut DocumentMut) {
    doc.as_table_mut().remove("model");
    let Some(profiles) = doc.get_mut("profiles").and_then(Item::as_table_mut) else {
        return;
    };
    for (_, profile) in profiles.iter_mut() {
        if let Some(profile) = profile.as_table_mut() {
            profile.remove("model");
        }
    }
}

fn set_model_selection(doc: &mut DocumentMut, default_model: Option<&str>) {
    remove_model_selection(doc);
    let Some(default_model) = default_model
        .map(str::trim)
        .filter(|model| !model.is_empty())
    else {
        return;
    };
    doc["model"] = value(default_model);
}

#[cfg(test)]
fn root_key_string(contents: &str, key: &str) -> Option<String> {
    let doc = contents.parse::<DocumentMut>().ok()?;
    doc.get(key).and_then(Item::as_str).map(ToString::to_string)
}

const BACKUP_RETENTION_COUNT: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartupBackupDirState {
    Cleanable {
        timestamp_ms: u128,
        files: Vec<(PathBuf, crate::fs_util::FileFingerprint)>,
        size_bytes: u64,
    },
    Protected {
        reason: String,
        size_bytes: u64,
        /// 仅受保留策略保护、用户确认后可以删除；恢复流程引用、锁占用或链接等情况为 false。
        overridable: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StartupBackupScannedEntry {
    pub path: PathBuf,
    pub dir_name: String,
    pub state: StartupBackupDirState,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StartupBackupDeleteOutcome {
    Cleaned {
        freed_bytes: u64,
        removed_files: usize,
    },
    Skipped(String),
}

fn parse_startup_backup_dir_timestamp(path: &Path) -> Option<u128> {
    let name = path.file_name()?.to_str()?;
    let (timestamp, pid) = name.split_once('-')?;
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    timestamp.parse::<u128>().ok()
}

fn runtime_config_lock_contended(config_dir: &Path) -> bool {
    let lock_path = config_dir.join(CODEY_RUNTIME_CONFIG_LOCK_FILE);
    let meta = match fs::symlink_metadata(&lock_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    if crate::fs_util::is_symlink_or_reparse_point(&meta) || !meta.is_file() {
        return true;
    }
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .open(&lock_path)
    {
        Ok(file) => match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(_) => true,
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

fn collect_backup_tree_files(
    root: &Path,
    dir: &Path,
    files: &mut Vec<(PathBuf, crate::fs_util::FileFingerprint)>,
    total_bytes: &mut u64,
) -> Result<(), String> {
    let meta = crate::fs_util::ensure_managed_non_symlink_path(root, dir)
        .map_err(|error| format!("备份目录核验未通过：{error}"))?;
    if !meta.is_dir() {
        return Err("备份目标不是普通目录".to_string());
    }
    for entry in fs::read_dir(dir).map_err(|error| format!("读取备份子目录失败：{error}"))?
    {
        let entry = entry.map_err(|error| format!("读取备份目录项失败：{error}"))?;
        let path = entry.path();
        if crate::storage_cleanup::excluded_cleanup_name(&entry.file_name().to_string_lossy()) {
            return Err("该目录包含必须保留的文件或子目录".to_string());
        }
        let entry_meta = fs::symlink_metadata(&path)
            .map_err(|error| format!("读取备份文件元数据失败：{error}"))?;
        if crate::fs_util::is_symlink_or_reparse_point(&entry_meta) {
            return Err(format!("备份目录包含符号链接：{}", path.display()));
        }
        if entry_meta.is_dir() {
            collect_backup_tree_files(root, &path, files, total_bytes)?;
        } else if entry_meta.is_file() {
            *total_bytes = total_bytes.saturating_add(entry_meta.len());
            files.push((
                path,
                crate::fs_util::FileFingerprint::from_metadata(&entry_meta),
            ));
        } else {
            return Err(format!("备份目录包含特殊文件：{}", path.display()));
        }
    }
    Ok(())
}

/// 纯只读扫描 `<config_dir>/codex-backups/`，核对最近 5 份保留策略与 `codex-lease.json` 引用。
pub(crate) fn inspect_startup_backups_at(
    config_dir: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> std::io::Result<Vec<StartupBackupScannedEntry>> {
    use std::sync::atomic::Ordering;

    let backup_root = config_dir.join("codex-backups");
    match fs::symlink_metadata(&backup_root) {
        Ok(meta) if crate::fs_util::is_symlink_or_reparse_point(&meta) => {
            return Ok(vec![StartupBackupScannedEntry {
                dir_name: "codex-backups".to_string(),
                path: backup_root,
                state: StartupBackupDirState::Protected {
                    reason: "启动备份根目录为符号链接，已拒绝跟随".to_string(),
                    size_bytes: 0,
                    overridable: false,
                },
            }]);
        }
        Ok(meta) if !meta.is_dir() => {
            return Ok(vec![StartupBackupScannedEntry {
                dir_name: "codex-backups".to_string(),
                path: backup_root,
                state: StartupBackupDirState::Protected {
                    reason: "启动备份路径不是普通目录".to_string(),
                    size_bytes: meta.len(),
                    overridable: false,
                },
            }]);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }

    let lock_busy = runtime_config_lock_contended(config_dir);
    let lease_reference = startup_backup_lease_reference(config_dir);

    struct ValidBackup {
        timestamp_ms: u128,
        dir_name: String,
        path: PathBuf,
        files: Vec<(PathBuf, crate::fs_util::FileFingerprint)>,
        size_bytes: u64,
    }

    let mut valid_backups = Vec::<ValidBackup>::new();
    let mut results = Vec::<StartupBackupScannedEntry>::new();

    for entry in fs::read_dir(&backup_root)? {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        let entry = entry?;
        let path = entry.path();
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        if crate::storage_cleanup::excluded_cleanup_name(&dir_name) {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if crate::fs_util::is_symlink_or_reparse_point(&meta) {
            results.push(StartupBackupScannedEntry {
                path,
                dir_name,
                state: StartupBackupDirState::Protected {
                    reason: "目录项为符号链接，已拒绝跟随".to_string(),
                    size_bytes: 0,
                    overridable: false,
                },
            });
            continue;
        }
        let mut files = Vec::new();
        let mut size_bytes = if meta.is_file() { meta.len() } else { 0 };
        let protected_reason = if meta.is_dir() {
            collect_backup_tree_files(config_dir, &path, &mut files, &mut size_bytes).err()
        } else if meta.is_file() {
            None
        } else {
            Some("备份路径包含特殊文件，保留原状".to_string())
        };
        let timestamp = meta
            .is_dir()
            .then(|| parse_startup_backup_dir_timestamp(&path))
            .flatten();
        let state = match (protected_reason, timestamp) {
            (Some(reason), _) => StartupBackupDirState::Protected {
                reason,
                size_bytes,
                overridable: false,
            },
            (None, Some(timestamp_ms)) => {
                files.sort_by(|a, b| a.0.cmp(&b.0));
                valid_backups.push(ValidBackup {
                    timestamp_ms,
                    dir_name,
                    path,
                    files,
                    size_bytes,
                });
                continue;
            }
            (None, None) => {
                let blocked = startup_backup_block_reason(lock_busy, &lease_reference, &path);
                let overridable = blocked.is_none();
                StartupBackupDirState::Protected {
                    reason: blocked
                        .unwrap_or_else(|| "目录项不属于已知启动配置备份格式".to_string()),
                    size_bytes,
                    overridable,
                }
            }
        };
        results.push(StartupBackupScannedEntry {
            path,
            dir_name,
            state,
        });
    }

    valid_backups.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| b.dir_name.cmp(&a.dir_name))
    });

    let mut retained = 0;
    for backup in valid_backups {
        let state = if let Some(reason) =
            startup_backup_block_reason(lock_busy, &lease_reference, &backup.path)
        {
            StartupBackupDirState::Protected {
                reason,
                size_bytes: backup.size_bytes,
                overridable: false,
            }
        } else if retained < BACKUP_RETENTION_COUNT {
            retained += 1;
            StartupBackupDirState::Protected {
                reason: format!(
                    "属于最近保留的 {} 份启动配置备份（第 {} 新）",
                    BACKUP_RETENTION_COUNT, retained
                ),
                size_bytes: backup.size_bytes,
                overridable: true,
            }
        } else {
            StartupBackupDirState::Cleanable {
                timestamp_ms: backup.timestamp_ms,
                files: backup.files,
                size_bytes: backup.size_bytes,
            }
        };
        results.push(StartupBackupScannedEntry {
            path: backup.path,
            dir_name: backup.dir_name,
            state,
        });
    }
    Ok(results)
}

fn remove_empty_dirs_bottom_up(dir: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if !crate::fs_util::is_symlink_or_reparse_point(&meta) && meta.is_dir() {
            remove_empty_dirs_bottom_up(&path)?;
        }
    }
    fs::remove_dir(dir)
}

fn startup_backup_lease_reference(config_dir: &Path) -> Result<Option<PathBuf>, String> {
    let marker = config_dir.join("codex-lease.json");
    match fs::symlink_metadata(&marker) {
        Ok(meta) if crate::fs_util::is_symlink_or_reparse_point(&meta) || !meta.is_file() => {
            Err("运行时租约文件状态异常，已保护启动备份".to_string())
        }
        Ok(_) => {
            let bytes =
                fs::read(&marker).map_err(|error| format!("无法读取运行时租约文件：{error}"))?;
            let lease: RuntimeConfigLease = serde_json::from_slice(&bytes)
                .map_err(|error| format!("运行时租约文件无法解析：{error}"))?;
            Ok(Some(lease.backup_dir))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("无法核对运行时租约文件：{error}")),
    }
}

fn startup_backup_block_reason(
    lock_busy: bool,
    lease_reference: &Result<Option<PathBuf>, String>,
    path: &Path,
) -> Option<String> {
    if lock_busy {
        return Some("运行时配置锁正在被占用，等待启动或修复任务结束".to_string());
    }
    match lease_reference {
        Err(reason) => Some(reason.clone()),
        Ok(Some(reference)) if crate::fs_util::managed_paths_overlap(reference, path) => {
            Some("该启动配置备份已被恢复流程引用".to_string())
        }
        Ok(_) => None,
    }
}

fn acquire_startup_backup_cleanup_lock(config_dir: &Path) -> Result<RuntimeConfigLock, String> {
    let lock_path = config_dir.join(CODEY_RUNTIME_CONFIG_LOCK_FILE);
    match fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.is_file() && !crate::fs_util::is_symlink_or_reparse_point(&meta) => {}
        Ok(_) => return Err("运行时配置锁路径不是普通文件".to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("无法核对运行时配置锁：{error}")),
    }
    let lock = RuntimeConfigLock::acquire_with_timeout(
        &config_dir.join("codex-lease.json"),
        Duration::from_millis(500),
    )
    .map_err(|error| format!("无法获取运行时配置锁：{error}"))?;
    let metadata = crate::fs_util::ensure_managed_non_symlink_path(config_dir, &lock_path)
        .map_err(|error| format!("无法复核运行时配置锁：{error}"))?;
    if !metadata.is_file() || !crate::fs_util::locked_file_matches_path(&lock.file, &lock_path) {
        return Err("运行时配置锁已被替换".to_string());
    }
    Ok(lock)
}

/// 在持有运行时配置锁且租约没有引用目标时执行手动清理。
pub(crate) fn with_startup_backup_unreferenced<T>(
    config_dir: &Path,
    target: &Path,
    action: impl FnOnce() -> T,
) -> Result<T, String> {
    if target.parent() != Some(config_dir.join("codex-backups").as_path()) {
        return Err("目标不在受管启动配置备份目录内".to_string());
    }
    if target
        .file_name()
        .is_some_and(|name| crate::storage_cleanup::excluded_cleanup_name(&name.to_string_lossy()))
    {
        return Err("该路径必须保留".to_string());
    }
    let _lock = acquire_startup_backup_cleanup_lock(config_dir)?;
    if let Some(reason) =
        startup_backup_block_reason(false, &startup_backup_lease_reference(config_dir), target)
    {
        return Err(reason);
    }
    let meta = crate::fs_util::ensure_managed_non_symlink_path(config_dir, target)
        .map_err(|error| format!("路径核验未通过：{error}"))?;
    if meta.is_dir() {
        collect_backup_tree_files(config_dir, target, &mut Vec::new(), &mut 0)?;
    } else if !meta.is_file() {
        return Err("备份路径包含特殊文件，保留原状".to_string());
    }
    Ok(action())
}

/// 在持有 `RuntimeConfigLock` 下重新核对租约引用、最近 5 份保留集与全部文件指纹后删除旧启动配置备份。
pub(crate) fn delete_verified_startup_backup_at(
    config_dir: &Path,
    backup_dir: &Path,
    expected_files: &[(PathBuf, crate::fs_util::FileFingerprint)],
) -> std::io::Result<StartupBackupDeleteOutcome> {
    let backup_root = config_dir.join("codex-backups");
    if backup_dir.parent() != Some(backup_root.as_path())
        || parse_startup_backup_dir_timestamp(backup_dir).is_none()
    {
        return Ok(StartupBackupDeleteOutcome::Skipped(
            "目标不在受管启动配置备份目录内".to_string(),
        ));
    }
    let _lock = match acquire_startup_backup_cleanup_lock(config_dir) {
        Ok(lock) => lock,
        Err(reason) => return Ok(StartupBackupDeleteOutcome::Skipped(reason)),
    };
    match crate::fs_util::ensure_managed_non_symlink_path(config_dir, backup_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Ok(StartupBackupDeleteOutcome::Skipped(
                "备份路径已不再是普通目录".to_string(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StartupBackupDeleteOutcome::Skipped(
                "该启动配置备份已不存在".to_string(),
            ));
        }
        Err(error) => {
            return Ok(StartupBackupDeleteOutcome::Skipped(format!(
                "路径核验未通过：{error}"
            )));
        }
    }

    let lease_reference = startup_backup_lease_reference(config_dir);
    if let Some(reason) = startup_backup_block_reason(false, &lease_reference, backup_dir) {
        return Ok(StartupBackupDeleteOutcome::Skipped(reason));
    }

    let mut current_valid = Vec::<(u128, String, PathBuf)>::new();
    for entry in fs::read_dir(&backup_root)? {
        let entry = entry?;
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if crate::fs_util::is_symlink_or_reparse_point(&meta) || !meta.is_dir() {
            continue;
        }
        if let Some(ts) = parse_startup_backup_dir_timestamp(&path)
            && startup_backup_block_reason(false, &lease_reference, &path).is_none()
            && collect_backup_tree_files(config_dir, &path, &mut Vec::new(), &mut 0).is_ok()
        {
            current_valid.push((ts, entry.file_name().to_string_lossy().into_owned(), path));
        }
    }
    current_valid.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    if current_valid
        .iter()
        .take(BACKUP_RETENTION_COUNT)
        .any(|(_, _, path)| path == backup_dir)
    {
        return Ok(StartupBackupDeleteOutcome::Skipped(
            "该副本当前位于最近 5 份保留窗口内，已跳过".to_string(),
        ));
    }

    let mut actual_files = Vec::new();
    let mut _total = 0u64;
    if let Err(reason) =
        collect_backup_tree_files(config_dir, backup_dir, &mut actual_files, &mut _total)
    {
        return Ok(StartupBackupDeleteOutcome::Skipped(reason));
    }
    actual_files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected_sorted = expected_files.to_vec();
    expected_sorted.sort_by(|a, b| a.0.cmp(&b.0));
    if actual_files != expected_sorted {
        return Ok(StartupBackupDeleteOutcome::Skipped(
            "扫描后该启动配置备份内容已发生变化".to_string(),
        ));
    }

    let mut freed_bytes = 0u64;
    let mut removed_files = 0usize;
    for (file_path, expected_fp) in &expected_sorted {
        let meta = crate::fs_util::ensure_managed_non_symlink_path(config_dir, file_path)?;
        if crate::fs_util::FileFingerprint::from_metadata(&meta) != *expected_fp {
            return Ok(StartupBackupDeleteOutcome::Skipped(
                "删除前复核发现备份文件已变化".to_string(),
            ));
        }
        fs::remove_file(file_path)?;
        freed_bytes = freed_bytes.saturating_add(meta.len());
        removed_files += 1;
    }
    remove_empty_dirs_bottom_up(backup_dir)?;
    Ok(StartupBackupDeleteOutcome::Cleaned {
        freed_bytes,
        removed_files,
    })
}

/// Best-effort retention for the launch backup root: keeps the newest few
/// `{timestamp}-{pid}` run directories plus any directory a live lease still
/// references, so crash recovery always finds its snapshot while stale runs
/// stop accumulating forever.
fn prune_stale_backup_dirs(backup_root: &Path, marker: &Path) {
    let protected = fs::read_to_string(marker)
        .ok()
        .and_then(|contents| serde_json::from_str::<RuntimeConfigLease>(&contents).ok())
        .map(|lease| lease.backup_dir);
    // Lease backup directories are named `<timestamp>-<pid>`; anything else in
    // the root (or the directory the live lease still points at) is left alone.
    crate::fs_util::prune_dirs(backup_root, BACKUP_RETENTION_COUNT, |path| {
        if protected.as_deref() == Some(path) {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        let (timestamp, pid) = name.split_once('-')?;
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        timestamp.parse::<u128>().ok()
    });
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cli_wrapper_lease_tests {
    use super::*;

    #[test]
    fn cli_wrapper_launch_source_restored_lease_rejects_stale_file() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let marker = config_path.with_file_name("codex-lease.json");
        let state: RuntimeConfigLease = serde_json::from_value(serde_json::json!({
            "launchId": "active", "backupDir": directory.path().join("backup")
        }))
        .unwrap();
        write_lease(&marker, &state).unwrap();
        crate::codex_startup_patch::write_windows_cli_wrapper_launch(
            &config_path,
            &directory.path().join("cli"),
            &["model=\"first\"".into()],
            true,
        )
        .unwrap();
        crate::codex_startup_patch::write_windows_cli_wrapper_launch(
            &config_path,
            &directory.path().join("second-cli"),
            &["model=\"second\"".into()],
            false,
        )
        .unwrap();
        let file = config_path.with_file_name("codex-cli-launch.json");
        let bytes = fs::read(&file).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["overrides"], serde_json::json!(["model=\"second\""]));
        assert_eq!(value["subagent"], false);
        let read_source = || Some((bytes.clone(), cli_wrapper_lease_id(&config_path).ok()));
        assert!(
            crate::codex_startup_patch::cli_wrapper_launch_source(None, true, read_source).is_ok()
        );
        assert!(restore_runtime_config_at(directory.path(), &marker, true).unwrap());
        assert!(file.exists());
        let error = crate::codex_startup_patch::cli_wrapper_launch_source(None, true, read_source)
            .unwrap_err();
        assert!(error.to_string().contains("缺少本次启动配置"));
    }
}
