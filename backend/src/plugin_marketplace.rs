use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use codey_runtime_core::plugin_marketplace as core;
use serde_json::{Value, json};

/// Repairs the official/local marketplace registration without touching the
/// Codex installation directory. The core crate owns the platform-specific
/// config format and embedded marketplace snapshot; Codey only exposes a small,
/// console-friendly status/repair API around it.
pub fn ensure_marketplaces(home: &Path, data_root: &Path) -> Result<Value> {
    let remote = core::ensure_openai_curated_remote_marketplace_available(home)
        .context("初始化 Codey 内置插件市场失败")?;
    let curated_changed =
        core::ensure_openai_curated_marketplace_config(home).context("迁移插件市场兼容配置失败")?;
    let retired = core::retire_managed_legacy_computer_use(home, Some(data_root))
        .context("清理旧版桌面操作插件失败")?;
    let core::CuratedMarketplaces {
        official,
        remote: remote_status,
    } = core::curated_marketplaces_status(home, Some(data_root))?;
    Ok(json!({
        "officialMarketplace": official.marketplace_root.is_some(),
        "officialPath": official.marketplace_root,
        "remoteMarketplace": remote_status.marketplace_root.is_some(),
        "remoteRegistered": remote_status.config_registered,
        "remotePath": remote_status.marketplace_root,
        "managedConfigCompatible": official.config_registered,
        "initializedRemote": remote.initialized,
        "configuredRemote": remote.configured,
        "configChanged": remote.configured || curated_changed || retired,
        "retiredLegacyComputerUse": retired,
    }))
}

/// Reads marketplace availability and registration without creating files or
/// changing Codex configuration. Repairs are deliberately kept in
/// `ensure_marketplaces` so opening Codey settings remains side-effect free.
pub fn marketplaces_status(home: &Path, data_root: &Path) -> Result<Value> {
    let core::CuratedMarketplaces { official, remote } =
        core::curated_marketplaces_status(home, Some(data_root))?;
    let official_marketplace = official.marketplace_root.is_some();
    let remote_marketplace = remote.marketplace_root.is_some();
    let managed_config_compatible = official.config_registered;
    let needs_repair =
        !remote_marketplace || !remote.config_registered || !managed_config_compatible;
    Ok(json!({
        "officialMarketplace": official_marketplace,
        "officialPath": official.marketplace_root,
        "remoteMarketplace": remote_marketplace,
        "remoteRegistered": remote.config_registered,
        "remotePath": remote.marketplace_root,
        "managedConfigCompatible": managed_config_compatible,
        "needsRepair": needs_repair,
    }))
}

pub(super) fn data_root() -> PathBuf {
    crate::config::default_config_path()
        .parent()
        .expect("Codey 配置缺少父目录")
        .to_path_buf()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn write_marketplace(home: &Path, directory: &str, name: &str, plugin: &str) {
        let root = home.join(".tmp").join(directory);
        fs::create_dir_all(root.join(".agents").join("plugins")).unwrap();
        let manifest_dir = root.join("plugins").join(plugin).join(".codex-plugin");
        fs::create_dir_all(&manifest_dir).unwrap();
        fs::write(
            manifest_dir.join("plugin.json"),
            json!({"name": plugin}).to_string(),
        )
        .unwrap();
        fs::write(
            root.join(".agents")
                .join("plugins")
                .join("marketplace.json"),
            serde_json::to_vec(&json!({
                "name": name,
                "plugins": [{"name": plugin, "path": format!("./plugins/{plugin}")}],
            }))
            .unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn marketplace_read_failures_are_not_repair_suggestions() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let config = home.join("config.toml");
        fs::write(&config, "private_key = [broken").unwrap();
        let error = marketplaces_status(home, home).unwrap_err().to_string();
        assert!(error.contains("config.toml"), "{error}");
        assert!(!error.contains("private_key"));
        assert!(!home.join(".tmp").exists());
        fs::remove_file(&config).unwrap();
        let index = home.join(".tmp/plugins-remote/.agents/plugins/marketplace.json");
        fs::create_dir_all(&index).unwrap();
        let error = marketplaces_status(home, home).unwrap_err().to_string();
        assert!(error.contains("marketplace.json"), "{error}");
        assert!(index.is_dir());
    }

    #[test]
    fn marketplace_status_is_read_only_when_repair_is_needed() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let config_path = home.join("config.toml");
        let original = b"model_provider = \"openai\"\n";
        fs::write(&config_path, original).unwrap();

        let status = marketplaces_status(home, home).unwrap();

        assert_eq!(status["needsRepair"], true);
        assert_eq!(status["officialMarketplace"], false);
        assert_eq!(status["remoteMarketplace"], false);
        assert_eq!(fs::read(&config_path).unwrap(), original);
        assert!(!home.join(".tmp").exists());
    }

    #[test]
    fn marketplace_repair_installs_the_embedded_snapshot() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();

        let repair = ensure_marketplaces(home, home).unwrap();
        let status = marketplaces_status(home, home).unwrap();

        assert_eq!(repair["initializedRemote"], true);
        assert_eq!(repair["configuredRemote"], true);
        assert_eq!(status["officialMarketplace"], false);
        assert_eq!(status["remoteMarketplace"], true);
        assert_eq!(status["remoteRegistered"], true);
        assert_eq!(status["managedConfigCompatible"], true);
        assert_eq!(status["needsRepair"], false);
    }

    #[test]
    fn repair_retires_owned_legacy_plugin_with_or_without_marketplace_config() {
        for registered in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let data = tempfile::tempdir().unwrap();
            let home = home.path();
            let data_root = data.path().canonicalize().unwrap();
            ensure_marketplaces(home, &data_root).unwrap();
            let root = data_root.join("marketplaces/codey-local");
            fs::create_dir_all(&root).unwrap();
            let marker = root.join(".codey-owner");
            let owner = b"Codey managed computer-use plugin v1\n";
            fs::write(&marker, owner).unwrap();
            let config_path = home.join("config.toml");
            let mut original = fs::read_to_string(&config_path).unwrap();
            original.push_str("\n[plugins.\"codey-computer-use@codey-local\"]\nenabled = false\n");
            if registered {
                original.push_str(&format!(
                    "\n[marketplaces.codey-local]\nsource_type = 'local'\nsource = {}\n",
                    toml_edit::value(root.to_string_lossy().as_ref()),
                ));
            }
            fs::write(&config_path, &original).unwrap();

            assert_eq!(
                marketplaces_status(home, &data_root).unwrap()["needsRepair"],
                true
            );
            assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
            assert_eq!(fs::read(&marker).unwrap(), owner);

            let repair = ensure_marketplaces(home, &data_root).unwrap();
            assert_eq!(repair["retiredLegacyComputerUse"], true);
            assert_eq!(repair["configChanged"], true);
            assert!(!root.exists());
            let config = fs::read_to_string(&config_path).unwrap();
            assert!(!config.contains("codey-local"));
            assert_eq!(
                marketplaces_status(home, &data_root).unwrap()["needsRepair"],
                false
            );
            assert_eq!(
                ensure_marketplaces(home, &data_root).unwrap()["retiredLegacyComputerUse"],
                false
            );
        }
    }

    #[test]
    fn repair_keeps_custom_marketplace_and_unowned_directory() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let home = home.path();
        let data_root = data.path().canonicalize().unwrap();
        ensure_marketplaces(home, &data_root).unwrap();
        let marker = data_root.join("marketplaces/codey-local/.codey-owner");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "different owner").unwrap();
        let config_path = home.join("config.toml");
        let mut original = fs::read_to_string(&config_path).unwrap();
        original.push_str("\n[marketplaces.codey-local]\nsource_type = 'local'\nsource = '/custom'\n\n[plugins.\"codey-computer-use@codey-local\"]\nenabled = true\n");
        fs::write(&config_path, &original).unwrap();

        let repair = ensure_marketplaces(home, &data_root).unwrap();

        assert_eq!(repair["retiredLegacyComputerUse"], false);
        assert_eq!(fs::read_to_string(&config_path).unwrap(), original);
        assert_eq!(fs::read_to_string(marker).unwrap(), "different owner");
        assert_eq!(
            marketplaces_status(home, &data_root).unwrap()["needsRepair"],
            false
        );
    }

    #[cfg(unix)]
    #[test]
    fn repair_does_not_follow_a_link_in_the_legacy_marketplace_path() {
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let data_root = data.path().canonicalize().unwrap();
        let external_root = target.path().join("codey-local");
        fs::create_dir(&external_root).unwrap();
        let marker = external_root.join(".codey-owner");
        let owner = b"Codey managed computer-use plugin v1\n";
        fs::write(&marker, owner).unwrap();
        std::os::unix::fs::symlink(target.path(), data_root.join("marketplaces")).unwrap();

        let repair = ensure_marketplaces(home.path(), &data_root).unwrap();

        assert_eq!(repair["retiredLegacyComputerUse"], false);
        assert_eq!(fs::read(&marker).unwrap(), owner);
    }

    #[test]
    fn marketplace_repair_replaces_managed_reserved_entries() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let official_root = home.join(".tmp").join("plugins");
        let remote_root = home.join(".tmp").join("plugins-remote");
        fs::write(
            home.join("config.toml"),
            format!(
                r#"model = "gpt-5"

[marketplaces.openai-curated]
source_type = "local"
source = {}

[marketplaces.openai-api-curated]
source_type = "local"
source = {}

[marketplaces.openai-curated-remote]
source_type = "local"
source = {}
"#,
                toml_edit::value(format!(r"\\?\{}", official_root.display())),
                toml_edit::value(format!(r"\\?\{}", official_root.display())),
                toml_edit::value(format!(r"\\?\{}", remote_root.display())),
            ),
        )
        .unwrap();

        let repair = ensure_marketplaces(home, home).unwrap();
        let status = marketplaces_status(home, home).unwrap();
        let config = fs::read_to_string(home.join("config.toml")).unwrap();
        let parsed = config.parse::<toml_edit::DocumentMut>().unwrap();
        let marketplaces = parsed["marketplaces"].as_table().unwrap();

        assert_eq!(repair["initializedRemote"], true);
        assert!(marketplaces.get("openai-curated").is_none());
        assert!(marketplaces.get("openai-api-curated").is_none());
        assert!(marketplaces.get("openai-curated-remote").is_none());
        assert_eq!(
            marketplaces["codey-curated"]["source"].as_str(),
            Some(
                if cfg!(windows) {
                    format!(r"\\?\{}", remote_root.display())
                } else {
                    remote_root.to_string_lossy().into_owned()
                }
                .as_str()
            )
        );
        assert_eq!(parsed["model"].as_str(), Some("gpt-5"));
        assert_eq!(status["needsRepair"], false);
    }

    #[test]
    fn marketplace_status_repairs_cached_remote_registration() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        write_marketplace(
            home,
            "plugins-remote",
            "openai-curated-remote",
            "product-design",
        );

        let before = marketplaces_status(home, home).unwrap();
        let repair = ensure_marketplaces(home, home).unwrap();
        let after = marketplaces_status(home, home).unwrap();

        assert_eq!(before["remoteMarketplace"], true);
        assert_eq!(before["remoteRegistered"], false);
        assert_eq!(before["needsRepair"], true);
        assert_eq!(repair["configuredRemote"], true);
        assert_eq!(after["remoteRegistered"], true);
        assert_eq!(after["managedConfigCompatible"], true);
        assert_eq!(after["needsRepair"], false);
    }
}
