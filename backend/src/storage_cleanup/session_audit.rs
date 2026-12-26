use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;

use anyhow::Result;

use super::codex_threads::{KnownThreads, session_index_ids};
use crate::rollout_file;
use crate::session_sources::{read_rollout_header_meta, session_files};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OrphanRolloutRecord {
    pub session_id: String,
    pub related_ids: Vec<String>,
    pub project: Option<String>,
    pub last_active_ms: Option<u64>,
    pub file_path: PathBuf,
    pub archived: bool,
    pub size_bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ReadonlySessionAudit {
    pub orphan_rollouts: Vec<OrphanRolloutRecord>,
    pub missing_rollout_index_entries: usize,
    pub unreadable_headers: Vec<(PathBuf, String)>,
    pub linked_session_paths: Vec<PathBuf>,
}

/// 缺失数按索引行统计，正文与数据库各自都能证明会话仍存在。
pub(super) fn inspect_sessions_readonly(
    home: &Path,
    cancelled: &AtomicBool,
) -> Result<ReadonlySessionAudit> {
    let mut audit = ReadonlySessionAudit::default();
    let mut registered = KnownThreads::registered_database_ids(home).map_err(anyhow::Error::msg)?;
    let index = session_index_ids(home).map_err(anyhow::Error::msg)?;
    let indexed: HashSet<_> = index.iter().collect();
    let mut present = HashSet::new();
    let mut groups = Vec::new();
    for path in session_files(home, Some(cancelled), &mut audit.linked_session_paths)? {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(audit);
        }
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if !rollout_file::is_rollout(&name) {
            continue;
        }
        let header = match read_rollout_header_meta(&path) {
            Ok(header) => header,
            Err(error) => {
                audit
                    .unreadable_headers
                    .push((path, format!("无法确认会话身份：{error:#}")));
                continue;
            }
        };
        present.extend(header.related_ids.iter().cloned());
        groups.push(header.related_ids.clone());
        // 压缩记录参与存活核对，保持在强制删除范围之外。
        if rollout_file::compressed(&path)
            || header
                .related_ids
                .iter()
                .any(|id| indexed.contains(id) || registered.contains(id))
        {
            continue;
        }
        let meta = fs::symlink_metadata(&path)?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        audit.orphan_rollouts.push(OrphanRolloutRecord {
            session_id: rollout_file::rollout_thread_id_from_filename(&name).unwrap_or(header.id),
            related_ids: header.related_ids,
            project: header.project,
            last_active_ms: modified.and_then(|d| u64::try_from(d.as_millis()).ok()),
            archived: path.starts_with(home.join("archived_sessions")),
            file_path: path,
            size_bytes: meta.len(),
        });
    }
    if audit.unreadable_headers.is_empty() && audit.linked_session_paths.is_empty() {
        audit.missing_rollout_index_entries = index
            .iter()
            .filter(|id| !registered.contains(id) && !present.contains(*id))
            .count();
    }
    // 登记会话的父会话和分叉来源可能只在对方头部中留有记录，读完全部头部后再排除。
    registered.extend_ids(index);
    registered.extend_related(&groups);
    audit
        .orphan_rollouts
        .retain(|orphan| !orphan.related_ids.iter().any(|id| registered.contains(id)));
    Ok(audit)
}
