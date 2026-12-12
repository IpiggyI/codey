//! Serialization and durable storage for the runtime subagent policy.
//!
//! Hook authorization decisions stay in the parent gate module; this module
//! owns only the policy and pending-update wire formats.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::subagent_policy::SubagentCatalogSnapshot;

use super::{
    RUNTIME_SUBAGENT_POLICY_FILE, RUNTIME_SUBAGENT_POLICY_PENDING_FILE,
    RUNTIME_SUBAGENT_POLICY_SCHEMA_VERSION, STATE_DIRECTORY,
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RuntimeSubagentPolicy {
    pub(super) schema_version: u32,
    pub(super) roles: BTreeMap<String, crate::config::SubagentRoleConfig>,
    pub(super) runtime_agent_hashes: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) catalog_provider_id: String,
    #[serde(default)]
    pub(super) available_models: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeSubagentPolicyUpdate {
    schema_version: u32,
    target_policy_sha256: String,
    #[serde(default)]
    owner_pid: Option<u32>,
    #[serde(default)]
    started_at_ms: Option<u64>,
    #[serde(default)]
    committed: bool,
}

pub(crate) fn runtime_subagent_policy_paths(home: &Path) -> (PathBuf, PathBuf) {
    let state_root = home.join(STATE_DIRECTORY);
    (
        state_root.join(RUNTIME_SUBAGENT_POLICY_FILE),
        state_root.join(RUNTIME_SUBAGENT_POLICY_PENDING_FILE),
    )
}

pub(crate) fn runtime_subagent_policy_bytes(
    roles: &BTreeMap<String, crate::config::SubagentRoleConfig>,
    runtime_agent_hashes: &BTreeMap<String, String>,
    catalog: &SubagentCatalogSnapshot,
) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(&RuntimeSubagentPolicy {
        schema_version: RUNTIME_SUBAGENT_POLICY_SCHEMA_VERSION,
        roles: roles.clone(),
        runtime_agent_hashes: runtime_agent_hashes.clone(),
        catalog_provider_id: catalog.provider_id.clone(),
        available_models: catalog.models.clone(),
    })
    .context("序列化 Codey 子代理运行时策略失败")
}

pub(crate) fn begin_runtime_subagent_policy_update(
    home: &Path,
    roles: &BTreeMap<String, crate::config::SubagentRoleConfig>,
    runtime_agent_hashes: &BTreeMap<String, String>,
    catalog: &SubagentCatalogSnapshot,
) -> Result<()> {
    let (_, pending_path) = runtime_subagent_policy_paths(home);
    let target = runtime_subagent_policy_bytes(roles, runtime_agent_hashes, catalog)?;
    let pending = RuntimeSubagentPolicyUpdate {
        schema_version: RUNTIME_SUBAGENT_POLICY_SCHEMA_VERSION,
        target_policy_sha256: crate::fs_util::sha256_hex(&target),
        owner_pid: Some(std::process::id()),
        started_at_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| elapsed.as_millis().try_into().ok()),
        committed: false,
    };
    write_pending_policy(&pending_path, &pending)
}

fn write_pending_policy(path: &Path, pending: &RuntimeSubagentPolicyUpdate) -> Result<()> {
    let bytes =
        serde_json::to_vec_pretty(pending).context("序列化 Codey 子代理运行时更新标记失败")?;
    crate::fs_util::atomic_write_private_with_parent(path, &bytes)
        .with_context(|| format!("写入 Codey 子代理运行时更新标记失败：{}", path.display()))
}

pub(crate) fn commit_runtime_subagent_policy(
    home: &Path,
    roles: &BTreeMap<String, crate::config::SubagentRoleConfig>,
    runtime_agent_hashes: &BTreeMap<String, String>,
    catalog: &SubagentCatalogSnapshot,
) -> Result<()> {
    let (policy_path, pending_path) = runtime_subagent_policy_paths(home);
    let policy = runtime_subagent_policy_bytes(roles, runtime_agent_hashes, catalog)?;
    crate::fs_util::atomic_write_private_with_parent(&policy_path, &policy)
        .with_context(|| format!("写入 Codey 子代理运行时策略失败：{}", policy_path.display()))?;
    if let Some(bytes) = read_optional_runtime_policy_file(&pending_path)?
        && let Ok(mut pending) = serde_json::from_slice::<RuntimeSubagentPolicyUpdate>(&bytes)
        && pending.owner_pid == Some(std::process::id())
        && pending.target_policy_sha256 == crate::fs_util::sha256_hex(&policy)
    {
        pending.committed = true;
        write_pending_policy(&pending_path, &pending)?;
    }
    remove_optional_runtime_policy_file(&pending_path)
}

pub(super) fn is_active_runtime_policy_update(
    policy_path: &Path,
    pending_path: &Path,
) -> Result<bool> {
    let Some(bytes) = read_optional_runtime_policy_file(pending_path)? else {
        return Ok(false);
    };
    let Ok(pending) = serde_json::from_slice::<RuntimeSubagentPolicyUpdate>(&bytes) else {
        return Ok(true);
    };
    // A dead writer may have left half-written role files. Only a confirmed
    // commit with the expected policy can be used before a serialized repair.
    if pending.schema_version != RUNTIME_SUBAGENT_POLICY_SCHEMA_VERSION
        || !pending.committed
        || pending.owner_pid.is_none_or(|pid| {
            crate::maintenance_lock::recorded_process_is_alive(pid, pending.started_at_ms)
        })
    {
        return Ok(true);
    }
    let committed_policy = read_optional_runtime_policy_file(policy_path)?;
    Ok(committed_policy
        .is_none_or(|policy| crate::fs_util::sha256_hex(&policy) != pending.target_policy_sha256)
        || read_optional_runtime_policy_file(pending_path)?
            .as_deref()
            .is_some_and(|current| current != bytes))
}

pub(crate) fn runtime_subagent_policy_matches(
    home: &Path,
    roles: &BTreeMap<String, crate::config::SubagentRoleConfig>,
    runtime_agent_hashes: &BTreeMap<String, String>,
    catalog: &SubagentCatalogSnapshot,
) -> Result<bool> {
    let (policy_path, pending_path) = runtime_subagent_policy_paths(home);
    if read_optional_runtime_policy_file(&pending_path)?.is_some() {
        return Ok(false);
    }
    let Some(actual) = read_optional_runtime_policy_file(&policy_path)? else {
        return Ok(false);
    };
    Ok(actual == runtime_subagent_policy_bytes(roles, runtime_agent_hashes, catalog)?)
}

pub(crate) fn clear_runtime_subagent_policy(home: &Path) -> Result<()> {
    let (policy_path, pending_path) = runtime_subagent_policy_paths(home);
    remove_optional_runtime_policy_file(&policy_path)?;
    remove_optional_runtime_policy_file(&pending_path)
}

pub(super) fn read_optional_runtime_policy_file(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "Codey 子代理运行时策略状态不是可信普通文件：{}",
        path.display()
    );
    crate::fs_util::read_bounded(path, 256 * 1024)
        .map(Some)
        .with_context(|| format!("读取 Codey 子代理运行时策略状态失败：{}", path.display()))
}

fn remove_optional_runtime_policy_file(path: &Path) -> Result<()> {
    crate::fs_util::remove_file_if_exists(path)
        .with_context(|| format!("清理 Codey 子代理运行时策略状态失败：{}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_update_only_unblocks_when_commit_and_policy_match() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let (policy, pending) = runtime_subagent_policy_paths(home);
        let roles = BTreeMap::new();
        let hashes = BTreeMap::new();
        let catalog = SubagentCatalogSnapshot::default();
        commit_runtime_subagent_policy(home, &roles, &hashes, &catalog).unwrap();
        begin_runtime_subagent_policy_update(home, &roles, &hashes, &catalog).unwrap();
        let mut update: RuntimeSubagentPolicyUpdate =
            serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
        assert_eq!(update.owner_pid, Some(std::process::id()));
        assert!(is_active_runtime_policy_update(&policy, &pending).unwrap());
        update.committed = true;
        write_pending_policy(&pending, &update).unwrap();
        assert!(is_active_runtime_policy_update(&policy, &pending).unwrap());
        update.owner_pid = Some(0);
        update.committed = false;
        write_pending_policy(&pending, &update).unwrap();
        assert!(is_active_runtime_policy_update(&policy, &pending).unwrap());
        update.committed = true;
        write_pending_policy(&pending, &update).unwrap();
        assert!(!is_active_runtime_policy_update(&policy, &pending).unwrap());
        assert!(pending.is_file());
        fs::write(&policy, b"different policy").unwrap();
        assert!(is_active_runtime_policy_update(&policy, &pending).unwrap());
        commit_runtime_subagent_policy(home, &roles, &hashes, &catalog).unwrap();
        assert!(!pending.exists());
        assert!(runtime_subagent_policy_matches(home, &roles, &hashes, &catalog).unwrap());
    }
}
