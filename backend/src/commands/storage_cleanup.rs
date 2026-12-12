use std::sync::Arc;

use crate::uuid::Uuid;
use serde_json::{Value, json};

use super::{AppState, argument, optional_argument, string_argument};
use crate::codex_config::codex_home;
use crate::storage_cleanup::{
    CancelFlag, ScanProgress, StorageCleanupRoots, default_codex_app_dirs,
    execute_storage_cleanup_with_options, reveal_verified_storage_path,
    scan_storage_cleanup_with_progress,
};

pub(super) struct ActiveStorageScan {
    pub scan_id: String,
    pub cancel: CancelFlag,
    pub progress: Arc<ScanProgress>,
}

pub(super) async fn invoke(
    state: &Arc<AppState>,
    command: &str,
    args: &Value,
) -> Result<Value, String> {
    match command {
        "scan_storage_cleanup" => start_scan(state, args).await,
        "cancel_storage_cleanup_scan" => cancel_scan(state, args).await,
        "get_storage_cleanup_scan_progress" => scan_progress(state, args).await,
        "execute_storage_cleanup" => execute_cleanup(state, args).await,
        "reveal_storage_cleanup_path" => reveal_path(state, args).await,
        _ => Err(format!("未知存储清理命令：{command}")),
    }
}

fn build_roots_from_state(state: &AppState) -> Result<StorageCleanupRoots, String> {
    let codey_config_dir = state
        .store
        .path()
        .parent()
        .ok_or_else(|| "Codey 配置路径缺少父目录".to_string())?
        .to_path_buf();
    let codex_home_dir = codex_home().to_path_buf();
    let codey_state_dir = codey_runtime_core::paths::default_app_state_dir();
    let app_dirs = default_codex_app_dirs();
    let distinct_real_dir = |candidate: std::path::PathBuf| -> Option<std::path::PathBuf> {
        let meta = std::fs::metadata(&candidate).ok()?;
        if !meta.is_dir() {
            return None;
        }
        let overlaps = [&codex_home_dir, &codey_config_dir, &codey_state_dir]
            .into_iter()
            .any(|existing| crate::fs_util::managed_paths_overlap(&candidate, existing));
        (!overlaps).then_some(candidate)
    };
    let (legacy_codey_dir, fastctx_dir) = crate::directories::BaseDirs::new()
        .map(|base| {
            (
                distinct_real_dir(base.home_dir().join(".codey")),
                distinct_real_dir(base.home_dir().join(".fastctx")),
            )
        })
        .unwrap_or((None, None));
    Ok(StorageCleanupRoots {
        codex_home: codex_home_dir,
        codex_app_data_dir: app_dirs.data_dir,
        codex_app_cache_dir: app_dirs.cache_dir,
        codex_bundle_cache_dir: app_dirs.bundle_cache_dir,
        codex_app_logs_dir: app_dirs.logs_dir,
        legacy_codey_dir,
        fastctx_dir,
        codey_config_dir,
        codey_state_dir,
    })
}

async fn start_scan(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let roots = build_roots_from_state(state)?;
    let requested_id = optional_argument::<String>(args, "scanId")?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let scan_id = requested_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let cancel = CancelFlag::new();
    let progress = Arc::new(ScanProgress::default());

    {
        let mut active = state.storage_cleanup_scan.lock().await;
        *state.storage_cleanup_snapshot.lock().await = None;
        if let Some(previous) = active.replace(ActiveStorageScan {
            scan_id: scan_id.clone(),
            cancel: cancel.clone(),
            progress: progress.clone(),
        }) {
            previous.cancel.cancel();
        }
    }

    let worker_id = scan_id.clone();
    let worker_cancel = cancel.clone();
    let worker_progress = progress.clone();
    let scan_outcome = tokio::task::spawn_blocking(move || {
        scan_storage_cleanup_with_progress(worker_id, roots, &worker_cancel, &worker_progress)
    })
    .await;

    let mut active = state.storage_cleanup_scan.lock().await;
    if !active
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(&current.progress, &progress))
    {
        return Ok(json!({ "status": "cancelled", "scanId": scan_id }));
    }
    *active = None;
    let Some((report, snapshot)) =
        scan_outcome.map_err(|error| format!("存储清理扫描任务异常退出：{error}"))?
    else {
        return Ok(json!({ "status": "cancelled", "scanId": scan_id }));
    };
    *state.storage_cleanup_snapshot.lock().await = Some(snapshot);
    drop(active);
    serde_json::to_value(report).map_err(|error| format!("序列化扫描结果失败：{error}"))
}

async fn cancel_scan(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let target_id = optional_argument::<String>(args, "scanId")?
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let mut active = state.storage_cleanup_scan.lock().await;
    if let Some(current) = active.as_ref()
        && target_id
            .as_deref()
            .is_none_or(|expected| expected == current.scan_id)
    {
        current.cancel.cancel();
        *active = None;
    }
    Ok(json!({ "status": "ok" }))
}

async fn scan_progress(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let scan_id = string_argument(args, "scanId")?;
    let active = state.storage_cleanup_scan.lock().await;
    let Some(current) = active.as_ref().filter(|current| current.scan_id == scan_id) else {
        return Ok(json!({ "status": "idle", "scanId": scan_id }));
    };
    let snapshot = current.progress.snapshot();
    Ok(json!({
        "status": "running",
        "scanId": scan_id,
        "total": snapshot.total,
        "completed": snapshot.completed,
        "running": snapshot.running,
    }))
}

async fn execute_cleanup(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let confirmed = argument::<bool>(args, "confirmed")?;
    if !confirmed {
        return Err("永久删除操作必须经过明确确认".to_string());
    }
    let scan_id = string_argument(args, "scanId")?;
    let selected_item_ids = argument::<Vec<String>>(args, "selectedItemIds")?;
    let confirmed_protected =
        optional_argument::<bool>(args, "confirmedProtected")?.unwrap_or(false);
    if selected_item_ids.is_empty() {
        return Err("未选择任何要清理的项目".to_string());
    }

    let snapshot = {
        let mut slot = state.storage_cleanup_snapshot.lock().await;
        match slot.as_ref() {
            Some(current) if current.scan_id == scan_id => slot.take().unwrap(),
            _ => {
                return Err("当前扫描结果已过期或已执行过清理，请重新扫描后再确认".to_string());
            }
        }
    };

    let report = tokio::task::spawn_blocking(move || {
        execute_storage_cleanup_with_options(snapshot, &selected_item_ids, confirmed_protected)
    })
    .await
    .map_err(|error| format!("存储清理执行任务异常退出：{error}"))?;

    serde_json::to_value(report).map_err(|error| format!("序列化清理结果失败：{error}"))
}

async fn reveal_path(state: &Arc<AppState>, args: &Value) -> Result<Value, String> {
    let scan_id = string_argument(args, "scanId")?;
    let path = string_argument(args, "path")?;
    let snapshot = {
        let slot = state.storage_cleanup_snapshot.lock().await;
        match slot.as_ref() {
            Some(current) if current.scan_id == scan_id => current.clone(),
            _ => return Err("当前扫描快照已失效，请重新扫描后查看位置".to_string()),
        }
    };
    tokio::task::spawn_blocking(move || reveal_verified_storage_path(&snapshot, &path))
        .await
        .map_err(|error| format!("打开目录位置任务异常退出：{error}"))??;
    Ok(json!({ "status": "ok" }))
}
