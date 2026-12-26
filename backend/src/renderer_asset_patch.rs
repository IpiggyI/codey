//! 渲染资产补丁服务：一条浏览器级 CDP 连接覆盖 Codex 的全部页面。
//!
//! Electron fuse 关闭后主进程 `protocol.handle` 改写不可用，这里改用 Fetch 域
//! 改写 `app://` 脚本响应。新页面经自动挂载在创建时暂停，Fetch 拦截落位后才
//! 放行；连接前已存在的页面直接挂上，只要尚未导航就能覆盖首个文档。拦截只匹配
//! 补丁名单里的语义脚本和带内容哈希的数字 chunk；正文不含补丁前置字面量的
//! 资产不送进页面求值，只记为无需改写。
//!
//! 补丁入口是纯函数，结果只取决于补丁脚本与资产内容，而 Codex 的资产文件名
//! 自带内容哈希：结果按「补丁脚本版本 + 文件名」缓存到磁盘，命中时在请求阶段
//! 直接 fulfill；未命中才取响应正文，在请求它的页面里跑一次补丁入口。错过首个
//! 文档的页面不强制重载，只在诊断里记为未覆盖。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
mod anchors;
mod cache;
mod startup;
use anchors::{compile_prefilter, renderer_patch_anchors_for_mode};
use cache::{CACHE_DIR_NAME, CachedAsset, PatchCache, StoredPatch};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use crate::error_log;

/// 页面补丁入口返回改写后的文本或 null，并在求值结果中记录已知失配数。
const RENDERER_ASSET_PATCH_SCRIPT: &str = include_str!("renderer_asset_patch.js");
/// 需要改写的脚本名前缀，与页面侧 isCodexRendererAssetUrl 的名单保持一致。
const PATCHABLE_ASSET_PREFIXES: [&str; 13] = [
    "app-initial",
    "app-primary",
    "app-shared",
    "codex-composer-adapter",
    "initialize-app-host-services",
    "renderer-app-server-managers",
    "webview-page",
    "general-settings",
    "model-list-filter",
    "windows-model-controls",
    "use-service-tier-settings",
    "read-service-tier-for-request",
    "subagent-activity-chip-group",
];
/// 仅在关闭宠物时改写的脚本：设置页预览资源，以及决定是否预热隐藏浮窗的运行时。
const PET_ASSET_PREFIXES: [&str; 4] = [
    "appearance-settings",
    "pet-settings",
    "pets-settings",
    "app-runtime",
];
/// CDP Fetch 的通配符不支持字符类；数字 chunk 先宽匹配，再在请求处理时严格筛选。
const NUMERIC_ASSET_URL_PATTERN: &str = "app://*/assets/?*.js*";
/// 带内容哈希的样式表资源；扫描未完成时宽匹配，请求处理时按哈希名严格筛选。
const CSS_ASSET_URL_PATTERN: &str = "app://*/assets/*.css*";
/// 宠物精灵图。rspack 构建保留可读文件名，按宠物 id 前缀识别；只在关闭宠物时拦截。
const PET_SPRITE_URL_PATTERN: &str = "app://*/assets/*-spritesheet-v*.webp*";
/// 未选择过宠物时 Codex 使用的内置形象。
const DEFAULT_AVATAR_ID: &str = "codex";
/// 等 Codex 调试端点就绪的总预算；超时后由下一次注入重新拉起服务。
const CONNECT_BUDGET: Duration = Duration::from_secs(60);
/// 端点未就绪时的重连间隔：主窗口通常在端点出现后数百毫秒内导航，间隔要短。
const CONNECT_RETRY_INTERVAL: Duration = Duration::from_millis(25);
/// 单条命令的应答预算；最慢的是在页面里改写十几 MB 的 bundle。
const COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
/// 整份 bundle 经 base64 后接近 20 MB，Chromium 把每条消息作为单帧发送。
const MAX_MESSAGE_BYTES: usize = 256 << 20;
/// 同时在页面里改写的资产数：每份改写都要在内存里持有数倍于 bundle 的副本。
const MAX_CONCURRENT_PATCHES: usize = 2;
const SESSION_DETACHED_ERROR: &str = "session detached";
static NEXT_MESSAGE_ID: AtomicU64 = AtomicU64::new(1);
static SERVICE: OnceLock<Mutex<Option<ServiceHandle>>> = OnceLock::new();

fn next_message_id() -> u64 {
    NEXT_MESSAGE_ID.fetch_add(1, Ordering::Relaxed)
}

fn service_slot() -> &'static Mutex<Option<ServiceHandle>> {
    SERVICE.get_or_init(|| Mutex::new(None))
}

/// 补丁脚本注入页面用的完整脚本：先放选项全局，再定义入口。
pub(crate) fn renderer_asset_patch_document_script(disable_pet: bool) -> String {
    let options = json!({ "disablePet": disable_pet });
    format!(
        "globalThis.__CODEY_RENDERER_PATCH_OPTIONS__ = {options};\n{RENDERER_ASSET_PATCH_SCRIPT}"
    )
}

#[cfg(test)]
pub(crate) fn test_patch_anchors() -> Result<Vec<String>> {
    renderer_patch_anchors_for_mode(RENDERER_ASSET_PATCH_SCRIPT, true)
}

struct ServiceHandle {
    debug_port: u16,
    disable_pet: bool,
    paths: Option<CodexPaths>,
    context: Arc<ServiceContext>,
    task: tokio::task::JoinHandle<()>,
}

/// 本次启动的 Codex 安装目录与数据目录：前者用于离线扫描前端资源，后者用于
/// 读取当前选中的宠物。
#[derive(Clone, Debug)]
pub(crate) struct CodexPaths {
    pub(crate) app_dir: PathBuf,
    pub(crate) codex_home: PathBuf,
}

/// Codex 启动前调用：替换旧服务，从端点一出现就开始挂载页面。
pub(crate) fn start_service(debug_port: u16, disable_pet: bool, paths: Option<CodexPaths>) {
    error_log::begin_renderer_patch_launch();
    start_service_at(
        debug_port,
        disable_pet,
        paths,
        crate::chrono::Utc::now(),
        true,
    );
}

fn start_service_at(
    debug_port: u16,
    disable_pet: bool,
    paths: Option<CodexPaths>,
    started_at: crate::chrono::DateTime<crate::chrono::Utc>,
    cold_start: bool,
) {
    let mut context = ServiceContext::new(disable_pet, default_cache_dir());
    context.started_at = started_at;
    context.startup_animation = cold_start;
    if let Some(paths) = &paths {
        context.start_asset_scan(paths);
    }
    let context = Arc::new(context);
    let task = tokio::spawn(run_service(debug_port, context.clone()));
    let previous = service_slot()
        .lock()
        .expect("patch service slot poisoned")
        .replace(ServiceHandle {
            debug_port,
            disable_pet,
            paths,
            context,
            task,
        });
    if let Some(previous) = previous {
        previous.task.abort();
    }
}

/// 注入路径调用：同一端口的服务仍在运行时什么都不做；重启时沿用上次启动
/// 登记的 Codex 路径。
pub(crate) fn ensure_service(debug_port: u16, disable_pet: bool) {
    let (running, paths, started_at) = {
        let slot = service_slot().lock().expect("patch service slot poisoned");
        let service = slot.as_ref();
        (
            service.is_some_and(|service| {
                service.debug_port == debug_port
                    && service.disable_pet == disable_pet
                    && !service.task.is_finished()
            }),
            service.and_then(|service| service.paths.clone()),
            service
                .map(|service| service.context.started_at)
                .unwrap_or_else(crate::chrono::Utc::now),
        )
    };
    if !running {
        start_service_at(debug_port, disable_pet, paths, started_at, false);
    }
}

/// 某个页面的拦截统计；服务未挂上该页面时返回 None。
pub(crate) fn page_stats(target_id: &str) -> Option<PageStats> {
    let slot = service_slot().lock().expect("patch service slot poisoned");
    slot.as_ref()?.context.page_stats(target_id)
}

pub(crate) fn mark_main_page(target_id: &str) {
    if let Some(service) = service_slot()
        .lock()
        .expect("patch service slot poisoned")
        .as_ref()
    {
        *service
            .context
            .main_target
            .lock()
            .expect("patch main target poisoned") = Some(target_id.to_string());
    }
}

pub(crate) fn component_status() -> Value {
    let context = service_slot()
        .lock()
        .expect("patch service slot poisoned")
        .as_ref()
        .map(|service| service.context.clone());
    context.map_or_else(
        || patch_component(None, None, &[], false),
        |context| {
            let target = context
                .main_target
                .lock()
                .expect("patch main target poisoned");
            let stats = target
                .as_deref()
                .and_then(|target| context.page_stats(target));
            let scan = context.scan.lock().expect("patch scan poisoned");
            let failures = error_log::renderer_patch_failures_since(context.started_at);
            match failures {
                Ok(labels) => {
                    let mut seen = context.failures.lock().expect("patch failures poisoned");
                    seen.extend(labels);
                    patch_component(
                        stats,
                        scan.as_ref(),
                        &seen.iter().cloned().collect::<Vec<_>>(),
                        context.disable_pet,
                    )
                }
                Err(error) => {
                    let mut status = patch_component(None, None, &[], context.disable_pet);
                    status["detail"] = json!(format!("等待错误日志读取恢复：{error:#}"));
                    status
                }
            }
        },
    )
}

fn patch_component(
    stats: Option<PageStats>,
    scan: Option<&crate::renderer_asset_scan::AssetScan>,
    runtime_failures: &[String],
    disable_pet: bool,
) -> Value {
    let mut component = json!({
        "id": "renderer-asset-patch", "name": "页面资源补丁", "visibility": "internal",
        "source": "builtin", "status": "executed", "detail": "等待资源扫描和主页面提前附着"
    });
    if !stats.is_some_and(|stats| stats.attached_before_load) {
        return component;
    }
    let Some(scan) = scan else {
        return component;
    };
    let mut failures = scan.missing_items(disable_pet);
    failures.extend_from_slice(runtime_failures);
    failures.sort();
    failures.dedup();
    component["status"] = json!(if failures.is_empty() {
        "effective"
    } else {
        "failed"
    });
    component["detail"] = json!("已核对当前安装包及本次启动的补丁记录");
    if !failures.is_empty() {
        component["error"] = json!(format!(
            "页面资源补丁不兼容，缺少前置字面量或无法唯一匹配：{}",
            failures.join("、")
        ));
    }
    component
}

/// `attachedBeforeLoad` 为 false 且 `patched` 为 0 说明挂上时首个文档已加载，
/// 本次运行的主 bundle 没有补丁。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PageStats {
    pub(crate) attached_before_load: bool,
    pub(crate) intercepted: u64,
    pub(crate) patched: u64,
    pub(crate) cache_hits: u64,
    pub(crate) skipped: u64,
    /// 补丁执行期上报的失败门控数，含部分改写成功的资源。
    pub(crate) failed_gates: u64,
    /// 关闭宠物时拦下的未选中宠物精灵图。
    pub(crate) blocked: u64,
}

struct PageEntry {
    target_id: String,
    stats: PageStats,
    patch_object_id: Arc<tokio::sync::Mutex<Option<String>>>,
}

type PendingAssetScan = tokio::task::JoinHandle<Result<crate::renderer_asset_scan::ScanOutcome>>;

struct CachedSelectedPet {
    home: PathBuf,
    stamp: crate::pet_slim_patch::GlobalStateStamp,
    pet_id: String,
}

struct ServiceContext {
    started_at: crate::chrono::DateTime<crate::chrono::Utc>,
    main_target: Mutex<Option<String>>,
    scan: Mutex<Option<crate::renderer_asset_scan::AssetScan>>,
    failures: Mutex<std::collections::BTreeSet<String>>,
    uncacheable_assets: Mutex<std::collections::HashSet<String>>,
    install_script: Arc<str>,
    /// 当前拦截规则。离线扫描完成后换成精确地址，并下发给已挂上的页面。
    patterns: Mutex<Value>,
    disable_pet: bool,
    /// Codex 数据目录；读取当前选中的宠物。
    codex_home: Option<PathBuf>,
    /// 按全局状态文件元数据缓存的选中宠物 id，避免每次拦截精灵图重复读盘解析。
    selected_pet: tokio::sync::Mutex<Option<CachedSelectedPet>>,
    /// 与连接调试端点并行进行的资源扫描，服务开始时取走。
    pending_scan: Mutex<Option<PendingAssetScan>>,
    /// 页面补丁的前置字面量；资源一个都不含时不必送进页面求值。
    prefilter: aho_corasick::AhoCorasick,
    cache: PatchCache,
    /// 按扁平化会话 id 记录已挂上的页面。
    pages: Mutex<HashMap<String, PageEntry>>,
    permits: tokio::sync::Semaphore,
    /// 只有启动路径注册动画。
    startup_animation: bool,
}

impl ServiceContext {
    fn new(disable_pet: bool, cache_dir: PathBuf) -> Self {
        let install_script: Arc<str> = Arc::from(renderer_asset_patch_document_script(disable_pet));
        let anchors = renderer_patch_anchors_for_mode(RENDERER_ASSET_PATCH_SCRIPT, disable_pet)
            .expect("renderer_asset_patch.js 内置前置字面量表无效");
        Self {
            started_at: crate::chrono::Utc::now(),
            main_target: Mutex::new(None),
            scan: Mutex::new(None),
            failures: Mutex::new(std::collections::BTreeSet::new()),
            uncacheable_assets: Mutex::new(std::collections::HashSet::new()),
            cache: PatchCache::new(cache_dir, &install_script),
            install_script,
            patterns: Mutex::new(fetch_patterns(disable_pet, None)),
            disable_pet,
            codex_home: None,
            selected_pet: tokio::sync::Mutex::new(None),
            pending_scan: Mutex::new(None),
            prefilter: compile_prefilter(&anchors).expect("无法编译内置补丁的预筛字面量"),
            pages: Mutex::new(HashMap::new()),
            permits: tokio::sync::Semaphore::new(MAX_CONCURRENT_PATCHES),
            startup_animation: false,
        }
    }

    fn start_asset_scan(&mut self, paths: &CodexPaths) {
        self.codex_home = Some(paths.codex_home.clone());
        let app_dir = paths.app_dir.clone();
        let cache_file = self
            .cache
            .dir
            .join(format!("{}-asset-scan.json", self.cache.tag));
        let anchors =
            renderer_patch_anchors_for_mode(RENDERER_ASSET_PATCH_SCRIPT, self.disable_pet)
                .expect("renderer_asset_patch.js 内置前置字面量表无效");
        *self
            .pending_scan
            .get_mut()
            .expect("asset scan slot poisoned") = Some(tokio::task::spawn_blocking(move || {
            crate::renderer_asset_scan::load_or_scan(&app_dir, &cache_file, &anchors)
        }));
    }

    fn cache_response(&self, url: &str, patch: Option<StoredPatch>) {
        let failed = self
            .uncacheable_assets
            .lock()
            .expect("patch cache exclusions poisoned")
            .contains(url);
        if !failed {
            self.cache.store_background(url, patch);
        }
    }

    fn current_patterns(&self) -> Value {
        let mut patterns = self
            .patterns
            .lock()
            .expect("patch pattern slot poisoned")
            .clone();
        if self.startup_animation {
            patterns
                .as_array_mut()
                .expect("fetch patterns are an array")
                .push(startup::asset_pattern());
        }
        patterns
    }

    /// 采用扫描结果；扫描失败时保留通配拦截，补丁照常生效。
    fn apply_asset_scan(
        &self,
        outcome: std::result::Result<
            Result<crate::renderer_asset_scan::ScanOutcome>,
            tokio::task::JoinError,
        >,
        started: std::time::Instant,
    ) -> bool {
        let outcome = match outcome {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => {
                log_service_event(
                    "renderer_asset_patch.asset_scan_failed",
                    json!({ "message": format!("{error:#}") }),
                );
                return false;
            }
            Err(error) => {
                log_service_event(
                    "renderer_asset_patch.asset_scan_failed",
                    json!({ "message": error.to_string() }),
                );
                return false;
            }
        };
        if let Some(message) = &outcome.cache_write_error {
            log_service_event(
                "renderer_asset_patch.asset_scan_cache_write_failed",
                json!({ "message": message }),
            );
        }
        log_service_event(
            "renderer_asset_patch.asset_scan",
            json!({
                "cached": outcome.cached,
                "numericChunks": outcome.scan.numeric_chunks,
                "candidates": outcome.scan.candidates.len(),
                "waitedMs": started.elapsed().as_millis() as u64,
            }),
        );
        *self.patterns.lock().expect("patch pattern slot poisoned") =
            fetch_patterns(self.disable_pet, Some(&outcome.scan));
        *self.scan.lock().expect("patch scan poisoned") = Some(outcome.scan);
        true
    }

    fn page_stats(&self, target_id: &str) -> Option<PageStats> {
        self.pages
            .lock()
            .expect("patch page registry poisoned")
            .values()
            .find(|page| page.target_id == target_id)
            .map(|page| page.stats)
    }

    fn has_session(&self, session_id: &str) -> bool {
        self.pages
            .lock()
            .expect("patch page registry poisoned")
            .contains_key(session_id)
    }

    fn patch_object_slot(
        &self,
        session_id: &str,
    ) -> Option<Arc<tokio::sync::Mutex<Option<String>>>> {
        self.pages
            .lock()
            .expect("patch page registry poisoned")
            .get(session_id)
            .map(|page| Arc::clone(&page.patch_object_id))
    }

    fn update_page(&self, session_id: &str, update: impl FnOnce(&mut PageStats)) {
        if let Some(page) = self
            .pages
            .lock()
            .expect("patch page registry poisoned")
            .get_mut(session_id)
        {
            update(&mut page.stats);
        }
    }
}

fn default_cache_dir() -> PathBuf {
    codey_runtime_core::paths::default_app_state_dir().join(CACHE_DIR_NAME)
}

pub(crate) const PATCH_CACHE_SUBDIR: &str = CACHE_DIR_NAME;
pub(crate) const PATCH_CACHE_TEMP_GRACE: Duration = cache::IN_FLIGHT_TEMP_GRACE;

#[derive(Clone, Debug, Default)]
pub(crate) struct ActivePatchCacheSnapshot {
    pub active_scan_file: Option<PathBuf>,
}

pub(crate) fn active_patch_cache_snapshot(cache_dir: &std::path::Path) -> ActivePatchCacheSnapshot {
    let slot = service_slot().lock().expect("patch service slot poisoned");
    let Some(service) = slot.as_ref() else {
        return ActivePatchCacheSnapshot::default();
    };
    if !crate::fs_util::same_managed_dir(&service.context.cache.dir, cache_dir) {
        return ActivePatchCacheSnapshot::default();
    }
    let scan_running = service
        .context
        .pending_scan
        .lock()
        .expect("asset scan slot poisoned")
        .as_ref()
        .is_some_and(|handle| !handle.is_finished());
    ActivePatchCacheSnapshot {
        active_scan_file: scan_running
            .then(|| cache_dir.join(format!("{}-asset-scan.json", service.context.cache.tag))),
    }
}

pub(crate) fn is_recognized_cache_file(file_name: &str) -> Option<String> {
    cache::recognized_patch_cache_entry_base(file_name)
}

pub(crate) fn is_recognized_cache_temp_file(file_name: &str) -> bool {
    cache::is_recognized_patch_cache_temp(file_name)
}

/// 在与运行期 `PatchCache` 协调互斥下执行文件清理回调，并同步淘汰内存 `unchanged_entries`。
pub(crate) fn with_coordinated_patch_cache_cleanup<R>(
    cache_dir: &std::path::Path,
    run: impl FnOnce(Option<&std::path::Path>) -> (R, Vec<String>),
) -> Result<R, String> {
    let context = {
        let slot = service_slot().lock().expect("patch service slot poisoned");
        slot.as_ref()
            .filter(|service| {
                crate::fs_util::same_managed_dir(&service.context.cache.dir, cache_dir)
            })
            .map(|service| Arc::clone(&service.context))
    };
    if let Some(context) = context {
        let Some(_guard) = context.cache.acquire_cleanup_guard() else {
            return Err("页面补丁缓存正在后台整理，请稍后重试".to_string());
        };
        let scan_running = context
            .pending_scan
            .lock()
            .expect("asset scan slot poisoned")
            .as_ref()
            .is_some_and(|handle| !handle.is_finished());
        let active_scan =
            scan_running.then(|| cache_dir.join(format!("{}-asset-scan.json", context.cache.tag)));
        let (result, removed_bases) = run(active_scan.as_deref());
        context.cache.remove_unchanged_keys(&removed_bases);
        Ok(result)
    } else {
        let (result, _removed_bases) = run(None);
        Ok(result)
    }
}

/// 只在请求阶段拦截名单内的脚本；未命中缓存的请求再要求暂停在响应阶段。
/// 数字 chunk 有扫描结果时只拦截候选地址，否则按通配地址拦截再在正文上预筛。
fn fetch_patterns(
    disable_pet: bool,
    scan: Option<&crate::renderer_asset_scan::AssetScan>,
) -> Value {
    let pet: &[&str] = if disable_pet {
        &PET_ASSET_PREFIXES
    } else {
        &[]
    };
    let mut patterns: Vec<Value> = PATCHABLE_ASSET_PREFIXES
        .iter()
        .chain(pet)
        .map(|prefix| {
            json!({
                "urlPattern": format!("app://*/assets/{prefix}*"),
                "resourceType": "Script",
                "requestStage": "Request",
            })
        })
        .collect();
    match scan {
        Some(scan) => {
            patterns.extend(scan.candidates.iter().map(|path| {
                let resource_type = if path.ends_with(".css") {
                    "Stylesheet"
                } else {
                    "Script"
                };
                json!({
                    "urlPattern": format!("app://*/assets/{path}*"),
                    "resourceType": resource_type,
                    "requestStage": "Request",
                })
            }));
        }
        None => {
            patterns.push(json!({
                "urlPattern": NUMERIC_ASSET_URL_PATTERN,
                "resourceType": "Script",
                "requestStage": "Request",
            }));
            patterns.push(json!({
                "urlPattern": CSS_ASSET_URL_PATTERN,
                "resourceType": "Stylesheet",
                "requestStage": "Request",
            }));
        }
    }
    if disable_pet {
        // Codex 以图片元素解码精灵图。
        patterns.push(json!({
            "urlPattern": PET_SPRITE_URL_PATTERN,
            "resourceType": "Image",
            "requestStage": "Request",
        }));
    }
    Value::Array(patterns)
}

/// 内置宠物精灵图的宠物 id，如 `null-signal-spritesheet-v7.e7af0b42f5.webp` 为
/// `null-signal`；不是精灵图时返回 None。
fn pet_sprite_id(url: &str) -> Option<String> {
    let url = reqwest::Url::parse(url).ok()?;
    if url.scheme() != "app" {
        return None;
    }
    let name = url.path().strip_prefix("/assets/")?;
    let stem = name.strip_suffix(".webp")?;
    let (pet, version) = stem.rsplit_once("-spritesheet-v")?;
    let (number, hash) = version.split_once('.')?;
    let valid_pet = !pet.is_empty()
        && pet
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    (valid_pet
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
        && (8..=32).contains(&hash.len())
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then(|| pet.to_string())
}

/// 当前选中的内置宠物；读不到设置时按 Codex 默认形象处理。自定义宠物使用
/// 自己的精灵图地址，不会与任何内置精灵图同名。
async fn selected_pet_id(context: &ServiceContext) -> String {
    let Some(home) = context.codex_home.clone() else {
        return DEFAULT_AVATAR_ID.to_string();
    };
    let mut cached = context.selected_pet.lock().await;
    let previous = cached.take();
    match tokio::task::spawn_blocking(move || -> (Option<CachedSelectedPet>, String) {
        let stamp = crate::pet_slim_patch::global_state_stamp(&home);
        if let Some(entry) = previous
            && entry.home == home
            && entry.stamp == stamp
        {
            let pet_id = entry.pet_id.clone();
            return (Some(entry), pet_id);
        }
        match crate::pet_slim_patch::selected_avatar_id(&home) {
            Ok(selected) => {
                let pet_id = selected.unwrap_or_else(|| DEFAULT_AVATAR_ID.to_string());
                (
                    Some(CachedSelectedPet {
                        home,
                        stamp,
                        pet_id: pet_id.clone(),
                    }),
                    pet_id,
                )
            }
            Err(error) => {
                log_service_event(
                    "renderer_asset_patch.selected_pet_unreadable",
                    json!({ "message": format!("{error:#}") }),
                );
                (None, DEFAULT_AVATAR_ID.to_string())
            }
        }
    })
    .await
    {
        Ok((next_cache, pet_id)) => {
            *cached = next_cache;
            pet_id
        }
        Err(_) => DEFAULT_AVATAR_ID.to_string(),
    }
}

/// 识别可改写的脚本 URL。语义文件名沿用旧版规则；数字 chunk 只接受根资源目录
/// 或 async 子目录下、数字 id 点 8 至 32 位十六进制哈希的 JavaScript。
fn is_patchable_asset_url(url: &str, disable_pet: bool) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    if url.scheme() != "app" {
        return false;
    }
    let path = url.path();
    if let Some(name) = path.strip_prefix("/assets/async/") {
        return numeric_asset_name(name) || css_asset_name(name);
    }
    let Some(name) = path.strip_prefix("/assets/") else {
        return false;
    };
    numeric_asset_name(name)
        || css_asset_name(name)
        || named_asset_name(name, &PATCHABLE_ASSET_PREFIXES)
        || (disable_pet && named_asset_name(name, &PET_ASSET_PREFIXES))
}

pub(crate) fn numeric_asset_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".js") else {
        return false;
    };
    let Some((id, hash)) = stem.split_once('.') else {
        return false;
    };
    !id.is_empty()
        && id.len() <= 10
        && id.bytes().all(|byte| byte.is_ascii_digit())
        && (8..=32).contains(&hash.len())
        && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn css_asset_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".css") else {
        return false;
    };
    !stem.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'~' | b'.'))
        && stem.split(['-', '~', '.']).any(|segment| {
            (8..=32).contains(&segment.len())
                && segment.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

fn named_asset_name(name: &str, prefixes: &[&str]) -> bool {
    let Some(stem) = [".js", ".mjs", ".cjs"]
        .iter()
        .find_map(|extension| name.strip_suffix(extension))
    else {
        return false;
    };
    prefixes.iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['~', '-']))
    })
}

type CommandResult = Result<Value, String>;
struct PendingCommand {
    session_id: Option<String>,
    respond: oneshot::Sender<CommandResult>,
}
type Pending = Arc<Mutex<HashMap<u64, PendingCommand>>>;

/// 浏览器端点上的命令通道；会话级命令带扁平化 sessionId。
#[derive(Clone)]
struct BrowserConnection {
    outgoing: mpsc::UnboundedSender<Message>,
    pending: Pending,
}

#[derive(serde::Serialize)]
struct CdpFrame<'a> {
    id: u64,
    method: &'a str,
    params: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none", rename = "sessionId")]
    session_id: Option<&'a str>,
}

impl BrowserConnection {
    fn frame(id: u64, method: &str, params: &Value, session_id: Option<&str>) -> Message {
        let encoded = serde_json::to_string(&CdpFrame {
            id,
            method,
            params,
            session_id,
        })
        .expect("CDP frame must serialize");
        Message::Text(encoded.into())
    }

    async fn call(&self, method: &str, params: Value, session_id: Option<&str>) -> Result<Value> {
        self.call_ref_with_timeout(method, &params, session_id, COMMAND_TIMEOUT)
            .await
    }

    async fn call_with_timeout(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        self.call_ref_with_timeout(method, &params, session_id, timeout)
            .await
    }

    async fn call_ref(
        &self,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> Result<Value> {
        self.call_ref_with_timeout(method, params, session_id, COMMAND_TIMEOUT)
            .await
    }

    async fn call_ref_with_timeout(
        &self,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        let id = next_message_id();
        let (respond, response) = oneshot::channel();
        self.pending
            .lock()
            .expect("patch command registry poisoned")
            .insert(
                id,
                PendingCommand {
                    session_id: session_id.map(str::to_string),
                    respond,
                },
            );
        if self
            .outgoing
            .send(Self::frame(id, method, params, session_id))
            .is_err()
        {
            self.pending
                .lock()
                .expect("patch command registry poisoned")
                .remove(&id);
            bail!("补丁服务连接已关闭，CDP command {method} 未发送");
        }
        match tokio::time::timeout(timeout, response).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => bail!("CDP command {method} failed: {error}"),
            Ok(Err(_)) => bail!("补丁服务连接已关闭，CDP command {method} 无响应"),
            Err(_) => {
                self.pending
                    .lock()
                    .expect("patch command registry poisoned")
                    .remove(&id);
                bail!("CDP command {method} timed out")
            }
        }
    }

    /// 会话已断开时立即失败其全部在途命令，避免死会话占满并发名额直到命令超时。
    fn fail_session(&self, session_id: &str) {
        let detached: Vec<PendingCommand> = {
            let mut pending = self
                .pending
                .lock()
                .expect("patch command registry poisoned");
            let ids: Vec<u64> = pending
                .iter()
                .filter(|(_, command)| command.session_id.as_deref() == Some(session_id))
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| pending.remove(&id))
                .collect()
        };
        for command in detached {
            let _ = command
                .respond
                .send(Err(SESSION_DETACHED_ERROR.to_string()));
        }
    }

    /// 不需要结果的命令（放行、恢复、分离）：应答到达时没有登记，直接丢弃。
    fn notify(&self, method: &str, params: Value, session_id: Option<&str>) {
        let _ = self
            .outgoing
            .send(Self::frame(next_message_id(), method, &params, session_id));
    }
}

async fn run_service(debug_port: u16, context: Arc<ServiceContext>) {
    let socket = match connect_browser(debug_port).await {
        Ok(socket) => socket,
        Err(error) => {
            log_service_event(
                "renderer_asset_patch.service_unavailable",
                json!({ "message": format!("{error:#}") }),
            );
            return;
        }
    };
    let prune_cache = context.cache.clone();
    tokio::task::spawn_blocking(move || prune_cache.prune_if_due());
    if let Err(error) = serve(socket, context).await {
        log_service_event(
            "renderer_asset_patch.service_failed",
            json!({ "message": format!("{error:#}") }),
        );
    }
}

async fn connect_browser(
    debug_port: u16,
) -> Result<codey_runtime_core::bridge::ConnectedCdpSocket> {
    let deadline = tokio::time::Instant::now() + CONNECT_BUDGET;
    loop {
        let attempt = async {
            let url = codey_runtime_core::cdp::browser_websocket_url(debug_port).await?;
            codey_runtime_core::bridge::connect_cdp_websocket_for_bulk_transfer(
                &url,
                MAX_MESSAGE_BYTES,
            )
            .await
        };
        match attempt.await {
            Ok(socket) => return Ok(socket),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(error).context("等待 Codex 调试端点超时");
            }
            Err(_) => tokio::time::sleep(CONNECT_RETRY_INTERVAL).await,
        }
    }
}

/// 在已连上的浏览器端点上运行服务，直到连接关闭（Codex 退出）。连接断开时
/// Chromium 会分离全部会话，暂停中的页面与请求随之放行。
async fn serve<S>(socket: S, context: Arc<ServiceContext>) -> Result<()>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>>
        + futures_util::Sink<Message, Error = tokio_tungstenite::tungstenite::Error>
        + Send
        + 'static,
{
    let (mut writer, mut reader) = socket.split();
    let (outgoing, mut outgoing_rx) = mpsc::unbounded_channel::<Message>();
    let writer_task = tokio::spawn(async move {
        while let Some(message) = outgoing_rx.recv().await {
            if writer.send(message).await.is_err() {
                break;
            }
        }
        let _ = writer.close().await;
    });
    let connection = BrowserConnection {
        outgoing,
        pending: Pending::default(),
    };
    let mut tasks = tokio::task::JoinSet::new();
    // 资源扫描与连接调试端点并行进行。已完成时（通常是读到缓存）在挂载页面
    // 前换上精确规则；未完成时先按通配规则挂载，完成后再更新各页面。
    let pending_scan = context
        .pending_scan
        .lock()
        .expect("asset scan slot poisoned")
        .take();
    if let Some(scan) = pending_scan {
        let started = std::time::Instant::now();
        if scan.is_finished() {
            context.apply_asset_scan(scan.await, started);
        } else {
            let (connection, context) = (connection.clone(), context.clone());
            tasks.spawn(async move {
                if context.apply_asset_scan(scan.await, started) {
                    refresh_fetch_patterns(&connection, &context).await;
                }
            });
        }
    }
    tasks.spawn(attach_pages(connection.clone(), context.clone()));
    let result = loop {
        tokio::select! {
            message = reader.next() => {
                let text = match message {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Close(_))) | None => break Ok(()),
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => break Err(error).context("读取补丁服务 CDP 消息失败"),
                };
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(id) = payload.get("id").and_then(Value::as_u64) {
                    let command = connection
                        .pending
                        .lock()
                        .expect("patch command registry poisoned")
                        .remove(&id);
                    if let Some(command) = command {
                        let _ = command.respond.send(match payload.get("error") {
                            Some(error) => Err(error.to_string()),
                            None => Ok(payload),
                        });
                    }
                    continue;
                }
                dispatch_event(payload, &connection, &context, &mut tasks);
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    };
    connection
        .pending
        .lock()
        .expect("patch command registry poisoned")
        .drain()
        .for_each(|(_, command)| {
            let _ = command
                .respond
                .send(Err("patch service closed".to_string()));
        });
    tasks.shutdown().await;
    drop(connection);
    let _ = writer_task.await;
    result
}

/// 把当前拦截规则下发给已挂上的页面；重复 Fetch.enable 会替换原有规则。
async fn refresh_fetch_patterns(connection: &BrowserConnection, context: &ServiceContext) {
    let patterns = context.current_patterns();
    let sessions: Vec<String> = context
        .pages
        .lock()
        .expect("patch page registry poisoned")
        .keys()
        .cloned()
        .collect();
    for session in sessions {
        if let Err(error) = connection
            .call(
                "Fetch.enable",
                json!({ "patterns": patterns }),
                Some(session.as_str()),
            )
            .await
        {
            log_service_event(
                "renderer_asset_patch.fetch_refresh_failed",
                json!({ "message": format!("{error:#}") }),
            );
        }
    }
}

/// 开启自动挂载并挂上已存在的页面。自动挂载只覆盖之后创建的目标，主窗口常在
/// 端点就绪前就已创建、稍后才导航，必须显式挂上。
async fn attach_pages(connection: BrowserConnection, context: Arc<ServiceContext>) {
    if let Err(error) = connection
        .call(
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }),
            None,
        )
        .await
    {
        log_service_event(
            "renderer_asset_patch.auto_attach_failed",
            json!({ "message": format!("{error:#}") }),
        );
    }
    let Ok(targets) = connection.call("Target.getTargets", json!({}), None).await else {
        return;
    };
    let target_ids: Vec<String> = targets["result"]["targetInfos"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|target| target["type"] == "page")
        .filter_map(|target| target["targetId"].as_str().map(str::to_string))
        .collect();
    for target_id in target_ids {
        if context.page_stats(&target_id).is_none() {
            // 挂载结果经 Target.attachedToTarget 事件统一处理。
            let _ = connection
                .call(
                    "Target.attachToTarget",
                    json!({ "targetId": target_id, "flatten": true }),
                    None,
                )
                .await;
        }
    }
}

fn dispatch_event(
    payload: Value,
    connection: &BrowserConnection,
    context: &Arc<ServiceContext>,
    tasks: &mut tokio::task::JoinSet<()>,
) {
    let Some(method) = payload.get("method").and_then(Value::as_str) else {
        return;
    };
    match method {
        "Target.attachedToTarget" => {
            tasks.spawn(on_attached(
                connection.clone(),
                context.clone(),
                payload["params"].clone(),
            ));
        }
        "Target.detachedFromTarget" => {
            if let Some(session_id) = payload["params"]["sessionId"].as_str() {
                context
                    .pages
                    .lock()
                    .expect("patch page registry poisoned")
                    .remove(session_id);
                connection.fail_session(session_id);
            }
        }
        "Fetch.requestPaused" => {
            let Some(session_id) = payload["sessionId"].as_str().map(str::to_string) else {
                return;
            };
            tasks.spawn(on_request_paused(
                connection.clone(),
                context.clone(),
                session_id,
                payload["params"].clone(),
            ));
        }
        _ => {}
    }
}

async fn on_attached(connection: BrowserConnection, context: Arc<ServiceContext>, params: Value) {
    let Some(session_id) = params["sessionId"].as_str() else {
        return;
    };
    let target = &params["targetInfo"];
    let target_id = target["targetId"].as_str().unwrap_or_default();
    let url = target["url"].as_str().unwrap_or_default();
    let waiting = params["waitingForDebugger"].as_bool().unwrap_or(false);
    let resume = || {
        if waiting {
            connection.notify(
                "Runtime.runIfWaitingForDebugger",
                json!({}),
                Some(session_id),
            );
        }
    };
    let detach = || {
        connection.notify(
            "Target.detachFromTarget",
            json!({ "sessionId": session_id }),
            None,
        );
    };
    if target["type"] != "page" {
        resume();
        detach();
        return;
    }
    let attached_before_load = waiting || url.is_empty() || url == "about:blank";
    {
        let mut pages = context.pages.lock().expect("patch page registry poisoned");
        if pages.values().any(|page| page.target_id == target_id) {
            drop(pages);
            resume();
            detach();
            return;
        }
        pages.insert(
            session_id.to_string(),
            PageEntry {
                target_id: target_id.to_string(),
                stats: PageStats {
                    attached_before_load,
                    ..PageStats::default()
                },
                patch_object_id: Arc::new(tokio::sync::Mutex::new(None)),
            },
        );
    }
    // Fetch 拦截由浏览器侧处理，页面暂停时也会应答；落位后才放行页面。
    if let Err(error) = connection
        .call(
            "Fetch.enable",
            json!({ "patterns": context.current_patterns() }),
            Some(session_id),
        )
        .await
    {
        log_service_event(
            "renderer_asset_patch.fetch_enable_failed",
            json!({ "targetId": target_id, "message": format!("{error:#}") }),
        );
        context
            .pages
            .lock()
            .expect("patch page registry poisoned")
            .remove(session_id);
        resume();
        detach();
        return;
    }
    log_service_event(
        "renderer_asset_patch.page_attached",
        json!({ "targetId": target_id, "stats": context.page_stats(target_id) }),
    );
    // 先恢复渲染器，避免 Page.enable 等待时阻塞资源拦截。
    resume();
    if context.startup_animation
        && startup::accepts_target_url(url)
        && let Err(error) = startup::register_player(&connection, session_id).await
    {
        log_service_event(
            "renderer_asset_patch.startup_script_failed",
            json!({ "targetId": target_id, "message": format!("{error:#}") }),
        );
    }
    if !attached_before_load && url.starts_with("app://") {
        log_service_event(
            "renderer_asset_patch.late_attach",
            json!({ "targetId": target_id, "url": url.split(['?', '#']).next() }),
        );
    }
}

async fn on_request_paused(
    connection: BrowserConnection,
    context: Arc<ServiceContext>,
    session_id: String,
    params: Value,
) {
    let Some(request_id) = params["requestId"].as_str() else {
        return;
    };
    let url = params["request"]["url"].as_str().unwrap_or_default();
    let session = Some(session_id.as_str());
    let pass_through = || {
        connection.notify(
            "Fetch.continueRequest",
            json!({ "requestId": request_id }),
            session,
        );
    };
    if context.startup_animation
        && let Some(asset) = startup::asset_response(url, &params)
    {
        if let Err(error) = connection
            .call("Fetch.fulfillRequest", asset, session)
            .await
        {
            log_patch_skip(url, format!("startup asset: {error:#}"));
            if context.has_session(&session_id) {
                pass_through();
            }
        }
        return;
    }
    if context.disable_pet
        && let Some(pet) = pet_sprite_id(url)
    {
        // 关闭宠物时只放行当前选中宠物的精灵图：语音浮窗仍会显示它，其余
        // 每张解码后约 13 MB，主要由设置页的选择网格一次性加载。
        if pet == selected_pet_id(&context).await {
            pass_through();
        } else {
            connection.notify(
                "Fetch.failRequest",
                json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
                session,
            );
            context.update_page(&session_id, |stats| stats.blocked += 1);
        }
        return;
    }
    if !is_patchable_asset_url(url, context.disable_pet) {
        pass_through();
        return;
    }
    let response_stage =
        params.get("responseStatusCode").is_some() || params.get("responseErrorReason").is_some();
    if !response_stage {
        context.update_page(&session_id, |stats| stats.intercepted += 1);
        if context.cache.is_known_unchanged(url) {
            context.update_page(&session_id, |stats| stats.cache_hits += 1);
            pass_through();
            return;
        }
        let Ok(permit) = context.permits.acquire().await else {
            pass_through();
            return;
        };
        if !context.has_session(&session_id) {
            return;
        }
        match context.cache.load(url).await {
            Some(CachedAsset::Patched(asset)) => {
                let mut params = json!({
                    "requestId": request_id,
                    "responseCode": asset.status,
                    "responseHeaders": asset.headers,
                });
                params["body"] = Value::String(asset.body_base64);
                let fulfilled = connection
                    .call("Fetch.fulfillRequest", params, session)
                    .await;
                match fulfilled {
                    Ok(_) => {
                        context.update_page(&session_id, |stats| {
                            stats.patched += 1;
                            stats.cache_hits += 1;
                        });
                    }
                    Err(error) => {
                        log_patch_skip(url, format!("fulfill cached: {error:#}"));
                        context.update_page(&session_id, |stats| stats.skipped += 1);
                        if context.has_session(&session_id) {
                            pass_through();
                        }
                    }
                }
            }
            Some(CachedAsset::Unchanged) => {
                context.update_page(&session_id, |stats| stats.cache_hits += 1);
                drop(permit);
                pass_through();
            }
            None => {
                drop(permit);
                let intercept = connection
                    .call(
                        "Fetch.continueRequest",
                        json!({ "requestId": request_id, "interceptResponse": true }),
                        session,
                    )
                    .await;
                if let Err(error) = intercept {
                    log_patch_skip(url, format!("interceptResponse: {error:#}"));
                    context.update_page(&session_id, |stats| stats.skipped += 1);
                    if context.has_session(&session_id) {
                        pass_through();
                    }
                }
            }
        }
        return;
    }
    let status = params["responseStatusCode"].as_i64().unwrap_or(0);
    if params.get("responseErrorReason").is_some() || !(200..300).contains(&status) {
        pass_through();
        return;
    }
    let Ok(permit) = context.permits.acquire().await else {
        pass_through();
        return;
    };
    if !context.has_session(&session_id) {
        return;
    }
    let headers = fresh_response_headers(
        params["responseHeaders"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );
    match patch_response(&connection, &context, &session_id, request_id, url).await {
        Ok(Some(patched)) => {
            let body_base64 =
                base64::engine::general_purpose::STANDARD.encode(patched.into_bytes());
            let mut params = json!({
                "requestId": request_id,
                "responseCode": status,
                "responseHeaders": headers,
                "body": body_base64,
            });
            let fulfilled = connection
                .call_ref("Fetch.fulfillRequest", &params, session)
                .await;
            drop(permit);
            if let Err(error) = fulfilled {
                log_patch_skip(url, format!("fulfillRequest: {error:#}"));
                context.update_page(&session_id, |stats| stats.skipped += 1);
                if context.has_session(&session_id) {
                    pass_through();
                }
                return;
            }
            context.update_page(&session_id, |stats| stats.patched += 1);
            let patch = StoredPatch {
                status,
                headers: match params["responseHeaders"].take() {
                    Value::Array(headers) => headers,
                    _ => unreachable!("responseHeaders was built from a Vec"),
                },
                body_base64: match params["body"].take() {
                    Value::String(body) => body,
                    _ => unreachable!("body was built from a String"),
                },
            };
            log_service_event(
                "renderer_asset_patch.rewrite",
                json!({ "url": url, "outcome": "patched" }),
            );
            context.cache_response(url, Some(patch));
        }
        Ok(None) => {
            drop(permit);
            log_service_event(
                "renderer_asset_patch.rewrite",
                json!({ "url": url, "outcome": "unchanged" }),
            );
            pass_through();
            context.cache_response(url, None);
        }
        Err(error) => {
            drop(permit);
            log_patch_skip(url, format!("{error:#}"));
            context.update_page(&session_id, |stats| stats.skipped += 1);
            if context.has_session(&session_id) {
                pass_through();
            }
        }
    }
}

const PATCH_CALL_FUNCTION: &str = r#"function(url,source){
    const outcome = {installed:false, logs:[], cachedFailures:0};
    const previous = globalThis.__codeyPatchLog;
    globalThis.__codeyPatchLog = record => outcome.logs.push(String(record));
    try {
        const entry = globalThis.__codeyRendererPatchEntry;
        if (typeof entry === "function") {
            outcome.patched = entry(url, source, outcome);
            outcome.installed = true;
        }
    } catch (error) {
        outcome.logs.push(String(error));
    } finally {
        if (previous === undefined) delete globalThis.__codeyPatchLog;
        else globalThis.__codeyPatchLog = previous;
    }
    return outcome;
}"#;

async fn install_patch_entry_object(
    connection: &BrowserConnection,
    install_script: &str,
    session: Option<&str>,
) -> Result<String> {
    let expression = format!(
        "(()=>{{if(typeof globalThis.__codeyRendererPatchEntry!==\"function\"){{{install_script}\n}}\
if(typeof globalThis.__codeyRendererPatchEntry!==\"function\")return null;\
return globalThis}})()"
    );
    let params = json!({
        "expression": expression,
        "returnByValue": false,
    });
    let response = connection.call("Runtime.evaluate", params, session).await?;
    if let Some(exception) = response["result"].get("exceptionDetails") {
        bail!("安装补丁入口抛出异常：{exception}");
    }
    response["result"]["result"]["objectId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
        .context("页面未能装上补丁入口")
}

async fn ensure_patch_object_id(
    connection: &BrowserConnection,
    context: &ServiceContext,
    session_id: &str,
    stale_id: Option<&str>,
) -> Result<(String, bool)> {
    let session = Some(session_id);
    if let Some(slot) = context.patch_object_slot(session_id) {
        let mut guard = slot.lock().await;
        if let Some(stale) = stale_id
            && guard.as_deref() == Some(stale)
        {
            *guard = None;
        }
        if let Some(existing) = guard.clone() {
            return Ok((existing, true));
        }
        let installed =
            install_patch_entry_object(connection, &context.install_script, session).await?;
        *guard = Some(installed.clone());
        return Ok((installed, false));
    }
    let installed =
        install_patch_entry_object(connection, &context.install_script, session).await?;
    Ok((installed, false))
}

fn parse_patch_outcome(mut response: Value) -> Result<PatchOutcome> {
    if let Some(exception) = response["result"].get("exceptionDetails") {
        bail!("补丁求值抛出异常：{exception}");
    }
    let outcome_value = response
        .get_mut("result")
        .and_then(|result| result.get_mut("result"))
        .and_then(|result| result.get_mut("value"))
        .map(Value::take)
        .unwrap_or(Value::Null);
    drop(response);
    serde_json::from_value(outcome_value).context("补丁求值结果格式无效")
}

fn should_retry_reused_patch(
    context: &ServiceContext,
    session_id: &str,
    first_result: &Result<PatchOutcome>,
) -> bool {
    if !context.has_session(session_id) {
        return false;
    }
    match first_result {
        Ok(outcome) => !outcome.installed,
        Err(error) => {
            let message = format!("{error:#}");
            !message.contains(SESSION_DETACHED_ERROR)
                && !message.contains("timed out")
                && !message.contains("补丁服务连接已关闭")
                && !message.contains("patch service closed")
        }
    }
}

/// 读取暂停响应的正文并在请求它的页面里跑补丁入口。`Ok(None)` 表示补丁确认
/// 不需要改写；页面里没装上入口或求值失败返回错误，结果不进缓存。
async fn patch_response(
    connection: &BrowserConnection,
    context: &ServiceContext,
    session_id: &str,
    request_id: &str,
    url: &str,
) -> Result<Option<String>> {
    let session = Some(session_id);
    let body = connection
        .call(
            "Fetch.getResponseBody",
            json!({ "requestId": request_id }),
            session,
        )
        .await?;
    let source = take_response_source(body)?;
    // 数字分包大多与补丁无关。先筛选前置字面量，避免传输无需改写的源码。
    if !context.prefilter.is_match(source.as_bytes()) {
        return Ok(None);
    }
    let (object_id, reused) = ensure_patch_object_id(connection, context, session_id, None).await?;
    let mut call_params = json!({
        "objectId": object_id,
        "functionDeclaration": PATCH_CALL_FUNCTION,
        "arguments": [
            { "value": url },
            { "value": source },
        ],
        "returnByValue": true,
    });
    let first_attempt = connection
        .call_ref("Runtime.callFunctionOn", &call_params, session)
        .await
        .and_then(parse_patch_outcome);
    let outcome = match first_attempt {
        Ok(outcome) if outcome.installed => outcome,
        first_result if reused && should_retry_reused_patch(context, session_id, &first_result) => {
            // 页面重载或执行上下文切换后缓存的 objectId 可能失效，重装入口后重试一次。
            let stale = call_params["objectId"].as_str().map(str::to_string);
            let (fresh_id, _) =
                ensure_patch_object_id(connection, context, session_id, stale.as_deref()).await?;
            call_params["objectId"] = Value::String(fresh_id);
            match connection
                .call_ref("Runtime.callFunctionOn", &call_params, session)
                .await
                .and_then(parse_patch_outcome)
            {
                Ok(outcome) => outcome,
                Err(retry_err) => {
                    if let Ok(outcome) = first_result {
                        for record in &outcome.logs {
                            record_patch_log(record);
                        }
                    }
                    return Err(retry_err);
                }
            }
        }
        Ok(outcome) => outcome,
        Err(error) => return Err(error),
    };
    // 同一页面会抑制重复失配日志；本次启动内始终禁止缓存失配资产。
    let failed_gates = outcome.cached_failures + outcome.logs.len() as u64;
    if failed_gates > 0 {
        context.update_page(session_id, |stats| stats.failed_gates += failed_gates);
        context
            .uncacheable_assets
            .lock()
            .expect("patch cache exclusions poisoned")
            .insert(url.to_string());
    }
    for record in &outcome.logs {
        record_patch_log(record);
    }
    if !outcome.installed {
        bail!("页面未能装上补丁入口");
    }
    Ok(outcome.patched)
}

fn take_response_source(mut body: Value) -> Result<String> {
    let base64_encoded = body
        .get("result")
        .and_then(|result| result.get("base64Encoded"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let raw = body
        .pointer_mut("/result/body")
        .and_then(|value| match value {
            Value::String(text) => Some(std::mem::take(text)),
            _ => None,
        })
        .unwrap_or_default();
    if !base64_encoded {
        return Ok(raw);
    }
    String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(raw)
            .context("响应正文 base64 解码失败")?,
    )
    .context("响应正文不是 UTF-8")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchOutcome {
    installed: bool,
    cached_failures: u64,
    #[serde(default)]
    patched: Option<String>,
    #[serde(default)]
    logs: Vec<String>,
}

fn record_patch_log(payload: &str) {
    let parsed: Value = serde_json::from_str(payload).unwrap_or_else(|_| json!({}));
    let operation = parsed
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("renderer_asset_patch");
    let message = parsed
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(payload);
    let context = parsed.get("context").cloned().unwrap_or_else(|| json!({}));
    error_log::record_failure("patch_failed", operation, message, context);
}

fn log_patch_skip(url: &str, reason: String) {
    log_service_event(
        "renderer_asset_patch.request_skipped",
        json!({ "url": url, "reason": reason }),
    );
}

fn log_service_event(event: &str, detail: Value) {
    let _ = codey_runtime_core::diagnostic_log::append_diagnostic_log(event, detail);
}

/// 改写后的资产长度、摘要与编码都变了，协议头里对应的字段必须剥掉，否则
/// Chromium 会按旧的长度或编码解析新正文。无名头一并丢弃。
fn fresh_response_headers(headers: &[Value]) -> Vec<Value> {
    const STALE_RESPONSE_HEADERS: [&str; 6] = [
        "content-encoding",
        "content-length",
        "content-md5",
        "digest",
        "etag",
        "last-modified",
    ];
    headers
        .iter()
        .filter(|header| {
            header
                .get("name")
                .and_then(Value::as_str)
                .map(|name| !STALE_RESPONSE_HEADERS.contains(&name.to_ascii_lowercase().as_str()))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests;
