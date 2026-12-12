use std::path::Path;

use anyhow::Result;
use codey_runtime_core::config_manager::ConfigManager;

use crate::{channels, codex_provider::configured_provider_id, config::CodeyConfig};

pub(crate) struct Conflict {
    pub configured_provider_id: String,
    channel_name: String,
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
pub(crate) enum Choice {
    FollowConfig,
    KeepChannel,
    Dismissed,
}

impl Conflict {
    pub(crate) fn detect(home: &Path, config: &CodeyConfig) -> Result<Option<Self>> {
        if config.selected_channel_id.is_none() {
            return Ok(None);
        }
        let loaded = ConfigManager::for_home(home).load()?;
        let document = loaded.document();
        let configured = configured_provider_id(document);
        if config.selected_channel_config_provider_id.as_deref() == Some(configured) {
            return Ok(None);
        }
        let resolved = channels::resolve(home, document, config)?;
        if configured == resolved.provider_id {
            return Ok(None);
        }
        Ok(resolved.channel_name.map(|channel_name| Self {
            configured_provider_id: configured.to_string(),
            channel_name,
        }))
    }

    pub(crate) fn description(&self) -> String {
        format!(
            "Codex 配置中的服务提供商：{}\nCodey 当前渠道：{}\n\n本次启动要使用哪个渠道？",
            self.configured_provider_id, self.channel_name
        )
    }

    pub(crate) fn apply(self, config: &mut CodeyConfig, choice: Choice) {
        match choice {
            Choice::FollowConfig => {
                config.selected_channel_id = None;
                config.selected_channel_config_provider_id = None;
            }
            Choice::KeepChannel => {
                config.selected_channel_config_provider_id = Some(self.configured_provider_id);
            }
            Choice::Dismissed => return,
        }
        config.settings_revision = config.settings_revision.saturating_add(1);
    }
}

pub(crate) async fn prompt(description: &str) -> Result<Choice, String> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        const FOLLOW: &str = "跟随 Codex 配置";
        const KEEP: &str = "保留 Codey 当前渠道";
        let description = description.to_owned();
        tokio::task::spawn_blocking(move || {
            match rfd::MessageDialog::new()
                .set_title("选择 Codey 启动渠道")
                .set_description(description)
                .set_level(rfd::MessageLevel::Warning)
                .set_buttons(rfd::MessageButtons::OkCancelCustom(
                    FOLLOW.into(),
                    KEEP.into(),
                ))
                .show()
            {
                rfd::MessageDialogResult::Custom(label) if label == FOLLOW => Choice::FollowConfig,
                rfd::MessageDialogResult::Custom(label) if label == KEEP => Choice::KeepChannel,
                _ => Choice::Dismissed,
            }
        })
        .await
        .map_err(|error| format!("渠道选择对话框任务异常退出：{error}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = description;
        Ok(Choice::Dismissed)
    }
}
