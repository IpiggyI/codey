mod feishu;
mod ntfy;
mod telegram;
mod wechat_claw;
mod wecom;

use anyhow::Result;
use reqwest::{Client, RequestBuilder};

use super::dispatcher::{DeliveryError, DeliveryFailure};
use super::{NotificationChannelConfig, NotificationChannelKind, NotificationEvent};

// 成功时保留服务给出的业务码。拒绝和无法确认送达必须分开，后者不能自动重发。
type Confirmation = Result<Option<i64>, DeliveryError>;

pub(super) trait NotificationChannelAdapter: Send + Sync {
    fn display_name(&self) -> &'static str;
    fn configuration_error(&self) -> Option<&'static str>;
    fn build_request(&self, client: &Client, event: &NotificationEvent) -> Result<RequestBuilder>;
    fn validate_response(&self, body: &str) -> Confirmation;
    fn sanitize_error(&self, error: &str) -> String;
}

pub(super) fn bounded_remote_message(message: &str) -> String {
    let normalized = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated = normalized.chars().take(200).collect::<String>();
    if truncated.is_empty() {
        "未知错误".to_string()
    } else {
        truncated
    }
}

pub(super) fn adapter_for(
    config: &NotificationChannelConfig,
) -> Box<dyn NotificationChannelAdapter + '_> {
    match config.kind {
        NotificationChannelKind::Feishu => Box::new(feishu::FeishuChannel::new(config)),
        NotificationChannelKind::Wecom => Box::new(wecom::WecomChannel::new(config)),
        NotificationChannelKind::Telegram => Box::new(telegram::TelegramChannel::new(config)),
        NotificationChannelKind::WechatClaw => {
            Box::new(wechat_claw::WechatClawChannel::new(config))
        }
        NotificationChannelKind::Ntfy => Box::new(ntfy::NtfyChannel::new(config)),
    }
}
