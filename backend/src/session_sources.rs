use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::fs_util::{ensure_managed_non_symlink_path, is_symlink_or_reparse_point};

pub(crate) const SESSION_DIRS: [&str; 2] = ["sessions", "archived_sessions"];
pub(crate) const SESSION_REFERENCE_COLUMNS: &[(&str, &str)] = &[
    ("threads", "id"),
    ("local_thread_catalog", "thread_id"),
    ("automation_runs", "thread_id"),
    ("inbox_items", "thread_id"),
    ("sessions", "id"),
    ("messages", "session_id"),
    ("thread_dynamic_tools", "thread_id"),
    ("thread_goals", "thread_id"),
    ("thread_spawn_edges", "parent_thread_id"),
    ("thread_spawn_edges", "child_thread_id"),
    ("stage1_outputs", "thread_id"),
    ("agent_job_items", "assigned_thread_id"),
];

pub(crate) fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// 提取文件名中出现的所有 UUID（子代理 rollout 文件名同时带父、子会话 ID）。
pub(crate) fn uuids_in(name: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = name.as_bytes();
    let mut index = 0;
    while index + 36 <= bytes.len() {
        if let Some(candidate) = name.get(index..index + 36)
            && is_uuid(candidate)
        {
            found.push(candidate.to_ascii_lowercase());
            index += 36;
        } else {
            index += 1;
        }
    }
    found
}

fn is_database_file(name: &str) -> bool {
    name == ".codex-global-state.sqlite"
        || ((name.ends_with(".sqlite") || name.ends_with(".sqlite3") || name.ends_with(".db"))
            && !name.starts_with('.')
            && (!crate::storage_cleanup::excluded_cleanup_name(name)
                || matches!(name, "codex-dev.db" | "codex-thread-summaries-dev.db")))
}

/// Codex 数据目录根部与 `sqlite/` 子目录中的数据库文件。
pub(crate) fn codex_database_files(codex_home: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for dir in [codex_home.to_path_buf(), codex_home.join("sqlite")] {
        let entries = match ensure_managed_non_symlink_path(codex_home, &dir)
            .and_then(|_| fs::read_dir(&dir))
        {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("无法读取数据库目录 {}：{error}", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("无法读取数据库目录项：{error}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_database_file(&name) {
                let metadata = ensure_managed_non_symlink_path(codex_home, &entry.path())
                    .map_err(|error| format!("无法核验数据库路径 {name}：{error}"))?;
                if !metadata.is_file() {
                    continue;
                }
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

/// 预览可以列出跳过的链接，删除和存活核对必须确认扫描完整。
pub(crate) fn session_files(
    home: &Path,
    cancel: Option<&AtomicBool>,
    links: &mut Vec<PathBuf>,
) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for dir in SESSION_DIRS {
        let root = home.join(dir);
        match fs::symlink_metadata(&root) {
            Ok(meta) if is_symlink_or_reparse_point(&meta) => {
                links.push(root);
                continue;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("读取会话目录失败：{}", root.display()));
            }
        }
        let start = files.len();
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            for entry in fs::read_dir(&path)
                .with_context(|| format!("扫描会话目录失败：{}", path.display()))?
            {
                if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                    return Ok(files);
                }
                let entry = entry?;
                let kind = entry.file_type()?;
                #[cfg(windows)]
                let linked = is_symlink_or_reparse_point(&entry.metadata()?);
                #[cfg(not(windows))]
                let linked = kind.is_symlink();
                if linked {
                    links.push(entry.path());
                } else if kind.is_dir() {
                    pending.push(entry.path());
                } else if kind.is_file() {
                    files.push(entry.path());
                }
            }
        }
        // 活跃会话优先于归档，同一目录内按日期分片排序。
        files[start..].sort_unstable();
    }
    Ok(files)
}

pub(crate) fn complete_session_files(home: &Path) -> Result<Vec<PathBuf>> {
    let mut links = Vec::new();
    let files = session_files(home, None, &mut links)?;
    if let Some(path) = links.first() {
        anyhow::bail!("会话目录包含链接，无法完整核对会话：{}", path.display());
    }
    Ok(files)
}

pub(crate) struct RolloutHeader {
    pub id: String,
    pub related_ids: Vec<String>,
    pub project: Option<String>,
}

pub(crate) fn read_rollout_header_meta(path: &Path) -> Result<RolloutHeader> {
    const MAX_HEADER_BYTES: u64 = 1024 * 1024;
    let file = crate::rollout_file::reader_current(path)?;
    let mut reader = BufReader::new(file).take(MAX_HEADER_BYTES + 1);
    let mut line = String::new();
    for _ in 0..16 {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        anyhow::ensure!(reader.limit() > 0, "会话头部超过 1 MiB");
        if line.trim().is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(&line)?;
        if record["type"] == "session_meta" {
            return header_identity(path, &record["payload"]);
        }
        // 早期 Codex 的记录没有 session_meta，第一条记录的顶层就是会话头部。
        if record.get("type").is_none()
            && record["id"].is_string()
            && record["timestamp"].is_string()
        {
            return header_identity(path, &record);
        }
    }
    anyhow::bail!("未找到会话头部")
}

fn header_identity(path: &Path, payload: &Value) -> Result<RolloutHeader> {
    let id = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("会话头部缺少有效 ID")?;
    let mut related_ids = uuids_in(&path.file_name().unwrap_or_default().to_string_lossy());
    for key in [
        "/id",
        "/session_id",
        "/thread_id",
        "/parent_thread_id",
        "/forked_from_id",
        "/source/subagent/thread_spawn/parent_thread_id",
    ] {
        if let Some(value) = payload.pointer(key).filter(|v| !v.is_null()) {
            let value = value
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .with_context(|| format!("会话头部标识无效：{key}"))?;
            related_ids.push(value.to_ascii_lowercase());
        }
    }
    related_ids.sort_unstable();
    related_ids.dedup();
    let project = payload["cwd"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(RolloutHeader {
        id: id.to_owned(),
        related_ids,
        project,
    })
}
