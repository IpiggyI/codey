//! Codex 前端资源的离线扫描。
//!
//! rspack 构建把前端拆成上万个数字 chunk。若按通配地址拦截，每个加载的 chunk
//! 都要经 CDP 暂停一次，冷启动还要整份读回正文再预筛。这里直接读取安装包里的
//! 资源，找出含补丁前置字面量的 chunk，补丁服务只拦截这些精确地址。结果按
//! 归档身份和补丁版本缓存，同一 Codex 版本只扫一次。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::renderer_asset_patch::{css_asset_name, numeric_asset_name};

/// ASAR 索引上限。Codex 26.1029 的索引约 3 MB，留足余量又不至于读入异常文件。
const MAX_ASAR_HEADER_BYTES: u64 = 64 << 20;
/// 单个脚本上限；超出说明归档异常，整次扫描作废并回到通配拦截。
const MAX_SCANNED_ASSET_BYTES: u64 = 64 << 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AssetScan {
    /// 资源目录中的数字 chunk 数；为 0 说明是按文件名拆分的构建。
    pub(crate) numeric_chunks: usize,
    /// 含补丁前置字面量的数字 chunk，路径相对资源目录，如 `async/24191.589dcc9878.js`。
    pub(crate) candidates: Vec<String>,
    pub(crate) items: Vec<ItemCoverage>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PatchItem {
    pub(crate) label: String,
    pub(crate) alternatives: Vec<Vec<String>>,
    pub(crate) legacy: Option<String>,
    #[serde(default)]
    pub(crate) disable_pet: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ItemCoverage {
    pub(crate) label: String,
    pub(crate) present: bool,
    pub(crate) legacy: Option<String>,
    pub(crate) disable_pet: bool,
}

pub(crate) fn patch_items() -> Result<Vec<PatchItem>> {
    let script = include_str!("renderer_asset_patch.js");
    let body = script
        .split_once("/*codey-renderer-patch-items*/")
        .context("缺少逐项补丁定义")?
        .1
        .split_once("/*end-codey-renderer-patch-items*/")
        .context("缺少逐项补丁定义结束标记")?
        .0;
    serde_json::from_str(body).context("逐项补丁定义无效")
}

struct Coverage {
    matcher: AhoCorasick,
    anchor_count: usize,
    found: Vec<bool>,
    alternatives: Vec<Vec<Vec<usize>>>,
    items: Vec<ItemCoverage>,
}

impl Coverage {
    fn new(anchors: &[String]) -> Result<Self> {
        let definitions = patch_items()?;
        let mut literals = anchors.to_vec();
        let alternatives = definitions
            .iter()
            .map(|item| {
                item.alternatives
                    .iter()
                    .map(|alt| {
                        let start = literals.len();
                        literals.extend(alt.iter().cloned());
                        (start..literals.len()).collect()
                    })
                    .collect()
            })
            .collect();
        Ok(Self {
            found: vec![false; literals.len()],
            matcher: AhoCorasick::new(literals)?,
            anchor_count: anchors.len(),
            alternatives,
            items: definitions
                .into_iter()
                .map(|item| ItemCoverage {
                    label: item.label,
                    present: false,
                    legacy: item.legacy,
                    disable_pet: item.disable_pet,
                })
                .collect(),
        })
    }

    fn observe(&mut self, bytes: &[u8]) -> bool {
        // 同一遍扫描更新逐项覆盖并筛选拦截候选。重叠搜索保留共享字面量的所有索引。
        self.found.fill(false);
        for hit in self.matcher.find_overlapping_iter(bytes) {
            self.found[hit.pattern().as_usize()] = true;
        }
        for (item, alternatives) in self.items.iter_mut().zip(&self.alternatives) {
            item.present |= alternatives
                .iter()
                .any(|alt| alt.iter().all(|index| self.found[*index]));
        }
        self.found[..self.anchor_count].contains(&true)
    }
}

impl AssetScan {
    pub(crate) fn missing_items(&self, disable_pet: bool) -> Vec<String> {
        self.items
            .iter()
            .filter(|item| {
                !item.present
                    && (self.numeric_chunks == 0 || item.legacy.is_none())
                    && (!item.disable_pet || disable_pet)
            })
            .map(|item| item.label.clone())
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceIdentity {
    path: String,
    len: u64,
    modified_ms: u128,
}

#[derive(Serialize, Deserialize)]
struct CachedScan {
    source: SourceIdentity,
    scan: AssetScan,
}

pub(crate) struct ScanOutcome {
    pub(crate) scan: AssetScan,
    pub(crate) cached: bool,
    /// 缓存写失败只影响下次启动的速度，本次结果照常使用；由调用方记录。
    pub(crate) cache_write_error: Option<String>,
}

/// 读取缓存或扫描安装包。缓存文件名已含补丁版本，前置字面量变化即失效。
pub(crate) fn load_or_scan(
    app_dir: &Path,
    cache_file: &Path,
    anchors: &[String],
) -> Result<ScanOutcome> {
    let source = AssetSource::locate(app_dir)?;
    let identity = source.identity()?;
    if let Some(scan) = read_cache(cache_file, &identity) {
        return Ok(ScanOutcome {
            scan,
            cached: true,
            cache_write_error: None,
        });
    }
    let scan = source.scan(anchors)?;
    let cached = CachedScan {
        source: identity,
        scan: scan.clone(),
    };
    let cache_write_error = serde_json::to_vec(&cached)
        .context("资源扫描缓存序列化失败")
        .and_then(|bytes| crate::fs_util::atomic_write(cache_file, &bytes))
        .err()
        .map(|error| format!("{error:#}"));
    Ok(ScanOutcome {
        scan,
        cached: false,
        cache_write_error,
    })
}

fn read_cache(cache_file: &Path, identity: &SourceIdentity) -> Option<AssetScan> {
    let cached: CachedScan = serde_json::from_slice(&std::fs::read(cache_file).ok()?).ok()?;
    (cached.source == *identity).then_some(cached.scan)
}

#[derive(Debug, PartialEq, Eq)]
enum AssetSource {
    /// `webview.asar` 或 `app.asar`；`unpacked` 指向同名 `.asar.unpacked` 目录。
    Asar { archive: PathBuf, unpacked: PathBuf },
    /// 未打包的 `resources/app` 目录。
    Directory { app: PathBuf },
}

impl AssetSource {
    fn locate(app_dir: &Path) -> Result<Self> {
        let resources = if app_dir
            .extension()
            .is_some_and(|extension| extension == "app")
        {
            vec![app_dir.join("Contents/Resources")]
        } else {
            vec![app_dir.join("resources"), app_dir.join("app/resources")]
        };
        for resources in resources {
            for archive_name in ["webview.asar", "app.asar"] {
                let archive = resources.join(archive_name);
                if archive.is_file() {
                    return Ok(Self::Asar {
                        unpacked: resources.join(format!("{archive_name}.unpacked")),
                        archive,
                    });
                }
            }
            let app = resources.join("app");
            if app.join("webview/assets").is_dir() {
                return Ok(Self::Directory { app });
            }
        }
        bail!("未找到 Codex 前端资源：{}", app_dir.display())
    }

    fn identity(&self) -> Result<SourceIdentity> {
        let path = match self {
            Self::Asar { archive, .. } => archive.clone(),
            Self::Directory { app } => app.join("webview/index.html"),
        };
        let metadata = std::fs::metadata(&path)
            .with_context(|| format!("无法读取 Codex 资源信息：{}", path.display()))?;
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |duration| duration.as_millis());
        Ok(SourceIdentity {
            path: path.to_string_lossy().into_owned(),
            len: metadata.len(),
            modified_ms,
        })
    }

    fn scan(&self, anchors: &[String]) -> Result<AssetScan> {
        match self {
            Self::Asar { archive, unpacked } => {
                scan_asar(archive, unpacked, anchors, |_, _| Ok(()))
            }
            Self::Directory { app } => scan_directory(&app.join("webview/assets"), anchors),
        }
    }
}

fn asset_entries<'a>(
    node: &'a serde_json::Map<String, Value>,
    prefix: &str,
    entries: &mut Vec<(String, &'a Value)>,
) {
    for (name, value) in node {
        let relative = format!("{prefix}{name}");
        if let Some(children) = value.get("files").and_then(Value::as_object) {
            asset_entries(children, &format!("{relative}/"), entries);
        } else if name.ends_with(".js") || css_asset_name(name) {
            entries.push((relative, value));
        }
    }
}

fn is_numeric_chunk(relative: &str) -> bool {
    numeric_asset_name(relative.strip_prefix("async/").unwrap_or(relative))
}

fn is_scannable_asset(relative: &str) -> bool {
    is_numeric_chunk(relative)
        || css_asset_name(relative.strip_prefix("async/").unwrap_or(relative))
}

fn scan_asar(
    archive: &Path,
    unpacked: &Path,
    anchors: &[String],
    mut on_candidate: impl FnMut(&str, &[u8]) -> Result<()>,
) -> Result<AssetScan> {
    let mut file = File::open(archive)
        .with_context(|| format!("无法打开 Codex 归档：{}", archive.display()))?;
    let archive_len = file.metadata().context("无法读取 Codex 归档大小")?.len();
    let mut prefix = [0u8; 16];
    file.read_exact(&mut prefix)
        .context("无法读取 ASAR 长度信息")?;
    let header_size = u64::from(u32::from_le_bytes(prefix[4..8].try_into()?));
    let json_size = u64::from(u32::from_le_bytes(prefix[12..16].try_into()?));
    ensure!(
        u32::from_le_bytes(prefix[0..4].try_into()?) == 4
            && header_size <= MAX_ASAR_HEADER_BYTES
            && json_size > 0
            && json_size + 8 <= header_size,
        "ASAR 索引长度无效"
    );
    let data_start = 8 + header_size;
    ensure!(data_start <= archive_len, "ASAR 索引超出归档长度");
    let mut header = vec![0u8; usize::try_from(json_size)?];
    file.read_exact(&mut header).context("无法读取 ASAR 索引")?;
    let header: Value = serde_json::from_slice(&header).context("无法解析 ASAR 索引")?;
    let assets = ["webview", "assets"]
        .iter()
        .try_fold(&header, |node, name| node.get("files")?.get(*name))
        .and_then(|node| node.get("files"))
        .and_then(Value::as_object)
        .context("ASAR 中没有 webview/assets 目录")?;

    let mut entries: Vec<(String, &Value)> = Vec::new();
    asset_entries(assets, "", &mut entries);
    let mut coverage = Coverage::new(anchors)?;
    let mut candidates = Vec::new();
    let mut buffer = Vec::new();
    for (relative, node) in &entries {
        let size = node
            .get("size")
            .and_then(Value::as_u64)
            .with_context(|| format!("ASAR 条目缺少大小：{relative}"))?;
        ensure!(size <= MAX_SCANNED_ASSET_BYTES, "ASAR 条目过大：{relative}");
        buffer.resize(usize::try_from(size)?, 0);
        if node.get("unpacked").and_then(Value::as_bool) == Some(true) {
            let path = unpacked.join("webview/assets").join(relative);
            File::open(&path)
                .and_then(|mut unpacked| unpacked.read_exact(&mut buffer))
                .with_context(|| format!("无法读取未打包资源：{}", path.display()))?;
        } else {
            let offset = node
                .get("offset")
                .and_then(Value::as_str)
                .and_then(|offset| offset.parse::<u64>().ok())
                .with_context(|| format!("ASAR 条目缺少偏移：{relative}"))?;
            let start = data_start
                .checked_add(offset)
                .filter(|start| {
                    start
                        .checked_add(size)
                        .is_some_and(|end| end <= archive_len)
                })
                .with_context(|| format!("ASAR 条目超出归档长度：{relative}"))?;
            file.seek(SeekFrom::Start(start))?;
            file.read_exact(&mut buffer)
                .with_context(|| format!("无法读取 ASAR 条目：{relative}"))?;
        }
        if coverage.observe(&buffer) && is_scannable_asset(relative) {
            on_candidate(relative, &buffer)?;
            candidates.push(relative.clone());
        }
    }
    candidates.sort();
    Ok(AssetScan {
        numeric_chunks: entries
            .iter()
            .filter(|(name, _)| is_numeric_chunk(name))
            .count(),
        candidates,
        items: coverage.items,
    })
}

fn scan_directory(assets: &Path, anchors: &[String]) -> Result<AssetScan> {
    fn walk(root: &Path, dir: &Path, paths: &mut Vec<String>) -> Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                walk(root, &entry.path(), paths)?;
            } else if entry.file_type()?.is_file()
                && (entry.path().extension().is_some_and(|ext| ext == "js")
                    || css_asset_name(&entry.file_name().to_string_lossy()))
            {
                paths.push(
                    entry
                        .path()
                        .strip_prefix(root)?
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
        Ok(())
    }
    let mut paths = Vec::new();
    walk(assets, assets, &mut paths)?;
    let mut coverage = Coverage::new(anchors)?;
    let mut candidates = Vec::new();
    let mut buffer = Vec::with_capacity(256 * 1024);
    for relative in &paths {
        let path = assets.join(relative);
        let size = std::fs::metadata(&path)?.len();
        ensure!(size <= MAX_SCANNED_ASSET_BYTES, "资源文件过大：{relative}");
        buffer.clear();
        File::open(&path)
            .and_then(|file| {
                file.take(MAX_SCANNED_ASSET_BYTES + 1)
                    .read_to_end(&mut buffer)
            })
            .with_context(|| format!("无法读取资源文件：{}", path.display()))?;
        ensure!(
            buffer.len() as u64 <= MAX_SCANNED_ASSET_BYTES,
            "资源文件过大：{relative}"
        );
        if coverage.observe(&buffer) && is_scannable_asset(relative) {
            candidates.push(relative.clone());
        }
    }
    candidates.sort();
    Ok(AssetScan {
        numeric_chunks: paths.iter().filter(|name| is_numeric_chunk(name)).count(),
        candidates,
        items: coverage.items,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "需要已安装的 Codex 和 Node.js，仅读取应用资源"]
    fn installed_renderer_assets() -> Result<()> {
        use std::io::{BufWriter, Write};
        use std::process::{Command, Stdio};

        let app =
            std::env::var_os("CODEY_TEST_CODEX_APP").context("请设置 CODEY_TEST_CODEX_APP")?;
        let AssetSource::Asar { archive, unpacked } = AssetSource::locate(Path::new(&app))? else {
            bail!("请选择包含 ASAR 归档的 Codex 安装目录");
        };
        let anchors = crate::renderer_asset_patch::test_patch_anchors()?;
        let mut checker = Command::new("node")
            .arg("--experimental-vm-modules")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../tests/helpers/installed-renderer.mjs"
            ))
            .stdin(Stdio::piped())
            .spawn()
            .context("无法启动 Node.js 渲染补丁检查")?;
        let mut input = BufWriter::new(checker.stdin.take().unwrap());
        let scan = scan_asar(&archive, &unpacked, &anchors, |name, bytes| {
            let source = std::str::from_utf8(bytes).with_context(|| name.to_owned())?;
            serde_json::to_writer(&mut input, &(name, source))?;
            writeln!(input)?;
            Ok(())
        });
        let flushed = input.flush();
        drop(input);
        let status = checker.wait()?;
        let missing = scan?.missing_items(true);
        flushed?;
        ensure!(missing.is_empty(), "缺少补丁项：{missing:?}");
        ensure!(status.success(), "安装包中的渲染资源未通过补丁检查");
        Ok(())
    }

    fn anchors() -> Vec<String> {
        vec![
            "sendMessageFromView".to_string(),
            "serviceTierAccess:".to_string(),
            ":has([data-state=open])".to_string(),
        ]
    }

    #[test]
    fn renderer_asset_real_package_has_no_offline_failures() {
        let Some(assets) = std::env::var_os("CODEY_REAL_WEBVIEW_ASSETS") else {
            eprintln!("未提供真实 Codex 包，跳过目录扫描");
            return;
        };
        let anchors = crate::renderer_asset_patch::test_patch_anchors().unwrap();
        let scan = scan_directory(Path::new(&assets), &anchors).unwrap();
        for disable_pet in [false, true] {
            let missing = scan.missing_items(disable_pet);
            assert!(missing.is_empty(), "disable_pet={disable_pet}: {missing:?}");
        }
        println!(
            "真实包存在项目：{:?}",
            scan.items
                .iter()
                .filter(|item| item.present)
                .map(|item| &item.label)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn renderer_asset_missing_one_item_is_exact_and_cached() {
        let temp = tempfile::tempdir().unwrap();
        let assets = temp.path().join("resources/app/webview/assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.parent().unwrap().join("index.html"), "fixture").unwrap();
        for (index, item) in patch_items().unwrap().iter().enumerate() {
            if item.label != "service tier access" {
                std::fs::write(
                    assets.join(format!("{index}.0123456789.js")),
                    item.alternatives[0].join(";"),
                )
                .unwrap();
            }
        }
        let cache = temp.path().join("scan.json");
        let first = load_or_scan(temp.path(), &cache, &anchors()).unwrap();
        assert_eq!(first.scan.missing_items(true), ["service tier access"]);
        let cached = load_or_scan(temp.path(), &cache, &anchors()).unwrap();
        assert!(cached.cached);
        assert_eq!(cached.scan, first.scan);
    }

    #[test]
    fn renderer_asset_legacy_avatar_and_pinned_scroll_absence_is_not_missing() {
        // 数字构建允许省略已由新版 Codex 取代的旧版项。
        let temp = tempfile::tempdir().unwrap();
        let assets = temp.path().join("resources/app/webview/assets");
        std::fs::create_dir_all(&assets).unwrap();
        std::fs::write(assets.parent().unwrap().join("index.html"), "fixture").unwrap();
        for (index, item) in patch_items().unwrap().iter().enumerate() {
            if !matches!(
                item.label.as_str(),
                "avatar overlay prewarm" | "thread resize pinned top"
            ) {
                std::fs::write(
                    assets.join(format!("{index}.0123456789.js")),
                    item.alternatives[0].join(";"),
                )
                .unwrap();
            }
        }
        let scan = load_or_scan(temp.path(), &temp.path().join("scan.json"), &anchors())
            .unwrap()
            .scan;
        assert!(scan.numeric_chunks > 0);
        assert!(
            scan.missing_items(true).is_empty(),
            "{:?}",
            scan.missing_items(true)
        );
    }

    #[test]
    fn renderer_asset_alternative_requires_literals_in_one_script() {
        let mut coverage = Coverage::new(&anchors()).unwrap();
        coverage.observe(b"supportsIndependentSpeedModes");
        coverage.observe(b"ultrafast_mode");
        assert!(
            !coverage
                .items
                .iter()
                .find(|item| item.label == "service tier access")
                .unwrap()
                .present
        );
        coverage.observe(b"supportsIndependentSpeedModes;ultrafast_mode");
        assert!(
            coverage
                .items
                .iter()
                .find(|item| item.label == "service tier access")
                .unwrap()
                .present
        );
    }

    /// 按 Electron ASAR 格式写一个最小归档：Pickle 头 + JSON 索引 + 正文。
    fn write_asar(path: &Path, files: &[(&str, &[u8])], unpacked: &[&str]) {
        let mut body = Vec::new();
        let mut tree = serde_json::json!({ "files": {} });
        for (relative, contents) in files {
            let mut node = &mut tree;
            let parts: Vec<&str> = relative.split('/').collect();
            for part in &parts[..parts.len() - 1] {
                node = node["files"]
                    .as_object_mut()
                    .unwrap()
                    .entry(part.to_string())
                    .or_insert_with(|| serde_json::json!({ "files": {} }));
            }
            let entry = if unpacked.contains(relative) {
                serde_json::json!({ "size": contents.len(), "unpacked": true })
            } else {
                let entry =
                    serde_json::json!({ "size": contents.len(), "offset": body.len().to_string() });
                body.extend_from_slice(contents);
                entry
            };
            node["files"][parts[parts.len() - 1]] = entry;
        }
        let json = serde_json::to_vec(&tree).unwrap();
        let padded = json.len().div_ceil(4) * 4;
        let header_size = (padded + 8) as u32;
        let mut archive = Vec::new();
        archive.extend_from_slice(&4u32.to_le_bytes());
        archive.extend_from_slice(&header_size.to_le_bytes());
        archive.extend_from_slice(&(header_size - 4).to_le_bytes());
        archive.extend_from_slice(&(json.len() as u32).to_le_bytes());
        archive.extend_from_slice(&json);
        archive.resize(8 + header_size as usize, 0);
        archive.extend_from_slice(&body);
        std::fs::write(path, archive).unwrap();
    }

    #[test]
    fn asar_scan_keeps_numeric_chunks_and_stylesheets_with_patch_anchors() {
        let temp = tempfile::tempdir().unwrap();
        let resources = temp.path().join("Codex.app/Contents/Resources");
        std::fs::create_dir_all(resources.join("app.asar.unpacked/webview/assets/async")).unwrap();
        std::fs::write(
            resources.join("app.asar.unpacked/webview/assets/async/5.dddddddddd.js"),
            b"x.sendMessageFromView(y)",
        )
        .unwrap();
        write_asar(
            &resources.join("app.asar"),
            &[
                ("package.json", b"{}"),
                ("webview/index.html", b"<html>"),
                ("webview/assets/1.aaaaaaaaaa.js", b"export const icon=1"),
                ("webview/assets/2.bbbbbbbbbb.js", b"{serviceTierAccess:a}"),
                (
                    "webview/assets/async/3.cccccccccc.js",
                    b"r?.sendMessageFromView&&r()",
                ),
                ("webview/assets/async/4.eeeeeeeeee.js", b"plain"),
                (
                    "webview/assets/async/e77f816560c6.css",
                    b".group:has([data-state=open]){opacity:1}",
                ),
                (
                    "webview/assets/app-initial-90eb4239.css",
                    b".group:has([data-state=open]){opacity:1}",
                ),
                (
                    "webview/assets/async/9012f383f623.css",
                    b".plain{color:red}",
                ),
                (
                    "webview/assets/async/5.dddddddddd.js",
                    b"x.sendMessageFromView(y)",
                ),
                (
                    "webview/assets/named-90eb42395b7d.js",
                    b"sendMessageFromView",
                ),
                (
                    "webview/assets/hoots-spritesheet-v8.52075ad356.webp",
                    b"RIFF",
                ),
            ],
            &["webview/assets/async/5.dddddddddd.js"],
        );
        let cache = temp.path().join("scan.json");
        let first = load_or_scan(&temp.path().join("Codex.app"), &cache, &anchors()).unwrap();
        assert!(!first.cached);
        assert_eq!(first.scan.numeric_chunks, 5);
        assert_eq!(
            first.scan.candidates,
            [
                "2.bbbbbbbbbb.js",
                "app-initial-90eb4239.css",
                "async/3.cccccccccc.js",
                "async/5.dddddddddd.js",
                "async/e77f816560c6.css"
            ]
        );
        let second = load_or_scan(&temp.path().join("Codex.app"), &cache, &anchors()).unwrap();
        assert!(second.cached);
        assert_eq!(second.scan, first.scan);
    }

    #[test]
    fn named_builds_report_no_numeric_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let resources = temp.path().join("Codex.app/Contents/Resources");
        std::fs::create_dir_all(&resources).unwrap();
        write_asar(
            &resources.join("app.asar"),
            &[(
                "webview/assets/app-initial-90eb42395b7d.js",
                b"sendMessageFromView",
            )],
            &[],
        );
        let scan = load_or_scan(
            &temp.path().join("Codex.app"),
            &temp.path().join("scan.json"),
            &anchors(),
        )
        .unwrap()
        .scan;
        assert_eq!(scan.numeric_chunks, 0);
        assert!(scan.candidates.is_empty());
    }

    #[test]
    fn unpacked_app_directories_are_scanned_and_a_changed_archive_rescans() {
        let temp = tempfile::tempdir().unwrap();
        let assets = temp.path().join("Codex/resources/app/webview/assets");
        std::fs::create_dir_all(assets.join("async")).unwrap();
        std::fs::write(assets.parent().unwrap().join("index.html"), b"<html>").unwrap();
        std::fs::write(assets.join("async/7.0123456789.js"), b"serviceTierAccess:").unwrap();
        std::fs::write(assets.join("8.0123456789.js"), b"none").unwrap();
        std::fs::write(
            assets.join("async/e77f816560c6.css"),
            b".group:has([data-state=open]){opacity:1}",
        )
        .unwrap();
        std::fs::write(
            assets.join("app-initial-90eb4239.css"),
            b".group:has([data-state=open]){opacity:1}",
        )
        .unwrap();
        std::fs::write(assets.join("async/9012f383f623.css"), b".plain{color:red}").unwrap();
        let cache = temp.path().join("scan.json");
        let app_dir = temp.path().join("Codex");
        let scan = load_or_scan(&app_dir, &cache, &anchors()).unwrap().scan;
        assert_eq!(
            scan.candidates,
            [
                "app-initial-90eb4239.css",
                "async/7.0123456789.js",
                "async/e77f816560c6.css"
            ]
        );
        assert_eq!(scan.numeric_chunks, 2);

        std::fs::write(
            assets.parent().unwrap().join("index.html"),
            b"<html>updated",
        )
        .unwrap();
        assert!(!load_or_scan(&app_dir, &cache, &anchors()).unwrap().cached);
    }

    #[test]
    fn missing_or_corrupt_archives_fail_instead_of_guessing() {
        let temp = tempfile::tempdir().unwrap();
        assert!(load_or_scan(temp.path(), &temp.path().join("scan.json"), &anchors()).is_err());
        let resources = temp.path().join("Codex.app/Contents/Resources");
        std::fs::create_dir_all(&resources).unwrap();
        std::fs::write(resources.join("app.asar"), b"not an archive").unwrap();
        assert!(
            load_or_scan(
                &temp.path().join("Codex.app"),
                &temp.path().join("scan.json"),
                &anchors()
            )
            .is_err()
        );
    }

    #[test]
    fn scan_handles_large_entries_and_backward_archive_offsets() {
        let temp = tempfile::tempdir().unwrap();
        let resources = temp.path().join("Codex.app/Contents/Resources");
        std::fs::create_dir_all(&resources).unwrap();
        let mut large = vec![b'x'; 65_530];
        large.extend_from_slice(b"sendMessageFromView");
        write_asar(
            &resources.join("app.asar"),
            &[
                ("webview/assets/async/1.aaaaaaaaaa.js", &large),
                ("webview/assets/2.bbbbbbbbbb.js", b"serviceTierAccess:"),
                ("webview/assets/async/3.cccccccccc.js", b"plain"),
            ],
            &[],
        );
        let scan = load_or_scan(
            &temp.path().join("Codex.app"),
            &temp.path().join("scan.json"),
            &anchors(),
        )
        .unwrap()
        .scan;
        assert_eq!(scan.numeric_chunks, 3);
        assert_eq!(
            scan.candidates,
            ["2.bbbbbbbbbb.js", "async/1.aaaaaaaaaa.js"]
        );
    }
    #[test]
    fn split_webview_asar_supersedes_the_legacy_cache_and_uses_its_own_unpacked_files() {
        let temp = tempfile::tempdir().unwrap();
        for layout in ["Codex.app/Contents/Resources", "Codex/app/resources"] {
            let resources = temp.path().join(layout);
            let app = resources.parent().unwrap().parent().unwrap();
            let unpacked = resources.join("webview.asar.unpacked/webview/assets/async");
            std::fs::create_dir_all(&unpacked).unwrap();
            let legacy = resources.join("app.asar");
            write_asar(
                &legacy,
                &[(
                    "webview/assets/1.aaaaaaaaaa.js",
                    b"serviceTierAccess:isLoading:",
                )],
                &[],
            );
            let cache = resources.join("scan.json");
            let original = load_or_scan(app, &cache, &anchors()).unwrap();
            assert_eq!(original.scan.candidates, ["1.aaaaaaaaaa.js"]);
            assert!(load_or_scan(app, &cache, &anchors()).unwrap().cached);

            write_asar(&legacy, &[("package.json", b"{}")], &[]);
            let webview = resources.join("webview.asar");
            let external = "webview/assets/async/3.cccccccccc.js";
            std::fs::write(unpacked.join("3.cccccccccc.js"), b"sendMessageFromView").unwrap();
            write_asar(
                &webview,
                &[
                    (
                        "webview/assets/2.bbbbbbbbbb.js",
                        b"serviceTierAccess:isLoading:",
                    ),
                    (external, b"sendMessageFromView"),
                ],
                &[external],
            );

            let source = AssetSource::locate(app).unwrap();
            // 按路径分量比较：Windows 上同一路径可能混用 / 与 \ 分隔符。
            assert_eq!(Path::new(&source.identity().unwrap().path), webview);
            let updated = load_or_scan(app, &cache, &anchors()).unwrap();
            assert!(!updated.cached);
            assert_eq!(
                updated.scan.candidates,
                ["2.bbbbbbbbbb.js", "async/3.cccccccccc.js"]
            );
            assert!(load_or_scan(app, &cache, &anchors()).unwrap().cached);
        }
    }

    #[test]
    fn synced_renderer_asset_literals_preserve_per_item_coverage() {
        let mut coverage = Coverage::new(&anchors()).unwrap();
        for (label, incomplete, complete) in [
            (
                "desktop appServices bootstrap export",
                "setAppHost:function(e){}",
                "setAppServices:function(e){}",
            ),
            (
                "hosted app server rpc client register",
                "Desktop host did not provide its AppServerManager service rpc:",
                "directPortGeneration:",
            ),
            (
                "local workspace file copy",
                "workspace-file-copy-contents .getQueryData( .FIVE_SECONDS",
                ".contents)",
            ),
            (
                "thread speed comparison",
                ".tierUnavailable(",
                ".serviceTiers?.find(",
            ),
            (
                "git live query retry backoff",
                r#""subscribe-live-query" "git-live-query-failed""#,
                r#""git-live-query-updated""#,
            ),
            (
                "save reading paragraph",
                "routeBookmark:{scrollTop: ?.hasSaved() data-content-search-unit-key",
                "threadScroll.restore",
            ),
            (
                "browser sidebar conversation disposer export",
                "removeConversationBrowserStateIfEmpty( ownerRoutePathsByConversation.delete(",
                "browser-sidebar-destroy-webview",
            ),
            (
                "file breadcrumb resize observer guard",
                "review.fileSource.breadcrumb.ariaLabel currentCSSZoom",
                r#""--path-width""#,
            ),
            (
                "durable host lsp configured languages skip",
                r#""lsp-configured-languages" .configuredLanguageIds("#,
                r#""login-required""#,
            ),
            (
                "in-progress null-phase worked-for guard",
                "workedCompletedAtMs: finalAssistantStartedAtMs:",
                r#""worked-for""#,
            ),
            (
                "in-progress null-phase collapse guard",
                "{isTurnInProgress: .phase==null&&",
                ".requestUserInputAsync==null",
            ),
            (
                "active conversation mark-read guard",
                "chatGptConversationQueryById$ isTranscriptVisible:",
                "?.dismissCurrent()",
            ),
            (
                "composer usage banner controller",
                "codex.upsellBanner.enterprise.warning.title onDismissImageGenerationLimit: canShowUsageBanners:",
                "lowerPriorityContent",
            ),
        ] {
            coverage.observe(incomplete.as_bytes());
            coverage.observe(complete.as_bytes());
            let index = coverage
                .items
                .iter()
                .position(|item| item.label == label)
                .unwrap();
            assert!(!coverage.items[index].present, "{label}");
            coverage.observe(format!("{incomplete} {complete}").as_bytes());
            assert!(coverage.items[index].present, "{label}");
        }
    }
}
