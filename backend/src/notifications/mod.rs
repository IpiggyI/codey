mod channels;
mod config;
mod dispatcher;
mod event;
mod formatting;
pub(crate) mod ilink;
pub(crate) mod outbox;

pub use config::{
    NotificationChannelConfig, NotificationChannelKind, NotificationChannelSessionStatus,
    WebhookConfig,
};
pub use dispatcher::NotificationDispatcher;
pub(crate) use dispatcher::{DeliveryFailure, notification_http_client};
pub use event::NotificationEvent;

#[cfg(test)]
tokio::task_local! {
    pub(crate) static LAST_ATTEMPT: std::cell::Cell<u32>;
}
