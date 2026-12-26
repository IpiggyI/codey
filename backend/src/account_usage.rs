use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use base64::{
    Engine as _,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use reqwest::{Client, RequestBuilder, StatusCode, header::ACCEPT};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod subscription;
pub(crate) use subscription::query_subscription_expiry;

static LAST_GOOD_USAGE_ENDPOINT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

const USAGE_ENDPOINTS: [&str; 2] = [
    "https://chatgpt.com/backend-api/wham/usage",
    "https://chatgpt.com/backend-api/api/codex/usage",
];
const ACCOUNT_USAGE_CACHE_TTL: Duration = Duration::from_secs(30);
const ACCOUNT_USAGE_FAILURE_BACKOFF_INITIAL: Duration = Duration::from_secs(60);
const ACCOUNT_USAGE_FAILURE_BACKOFF_MAX: Duration = Duration::from_secs(5 * 60);
// 重置次数的过期明细是独立接口。单次的过期时间发放后不变，按账号缓存较久，
// 避免每次刷新额度都多打一次明细请求；明细失败后较长时间不再重试。
const RESET_CREDIT_DETAILS_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const RESET_CREDIT_DETAILS_RETRY: Duration = Duration::from_secs(30 * 60);
const ACCOUNT_USAGE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ACCOUNT_USAGE_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_JWT_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_JWT_PAYLOAD_ENCODED_BYTES: usize = 96 * 1024;
// Local-router requests only need eventual auth-file invalidation. Rechecking once per
// second avoids filesystem work on every request while keeping account switches prompt.
#[cfg(test)]
const OFFICIAL_AUTH_REVALIDATE_TTL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OfficialAuth {
    pub(crate) access_token: String,
    pub(crate) account_id: Option<String>,
    pub(crate) account_label: Option<String>,
}

async fn usage_auth_bytes(home: &Path) -> Result<(Vec<u8>, String)> {
    let path = home.join("auth.json");
    tokio::task::spawn_blocking(move || {
        let bytes = fs::read(path).context("未找到 Codex 官方登录信息")?;
        let fingerprint = crate::fs_util::sha256_hex(&bytes);
        Ok((bytes, fingerprint))
    })
    .await
    .context("官方登录信息读取任务异常退出")?
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct OfficialAuthCache {
    cached: Option<std::result::Result<OfficialAuth, String>>,
    expires_at: Option<Instant>,
}

#[cfg(test)]
impl OfficialAuthCache {
    /// Returns the cached auth (or cached read failure) without touching the filesystem.
    /// Callers that miss can perform the blocking read outside their mutex, then [`Self::store`]
    /// the result under a short lock.
    pub(crate) fn get(&self, now: Instant) -> Option<std::result::Result<OfficialAuth, String>> {
        self.expires_at
            .filter(|expires_at| now < *expires_at)
            .and_then(|_| self.cached.clone())
    }

    /// Stores an auth-file read result for the short revalidation interval.
    pub(crate) fn store(
        &mut self,
        result: Result<OfficialAuth>,
        now: Instant,
    ) -> Result<OfficialAuth> {
        let result = result.map_err(|error| error.to_string());
        self.cached = Some(result.clone());
        self.expires_at = Some(now + OFFICIAL_AUTH_REVALIDATE_TTL);
        result.map_err(anyhow::Error::msg)
    }

    #[cfg(test)]
    fn read_at(&mut self, path: &Path, now: Instant) -> Result<OfficialAuth> {
        match self.get(now) {
            Some(result) => result.map_err(anyhow::Error::msg),
            None => self.store(read_official_auth(path), now),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsageSnapshot {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<AccountUsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<AccountUsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<AccountCredits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits: Option<AccountResetCredits>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_limits: Vec<AccountUsageLimitGroup>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    pub fetched_at: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsageWindow {
    pub used_percent: f64,
    pub window_minutes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AccountUsageLimitGroup {
    pub limit_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<AccountUsageWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<AccountUsageWindow>,
    pub blocked: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountCredits {
    pub has_credits: bool,
    pub unlimited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AccountResetCredits {
    #[serde(default)]
    pub available_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_expires_at: Option<u64>,
    /// 各次重置未过期的过期时间（升序）；明细不可用或没有过期时间时为空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expires_at: Vec<u64>,
}

/// 上次取得的重置次数明细。剩余次数减去其后已自然过期的条数仍等于当前次数时
/// 直接复用；次数对不上（核销或新发放）或超过 TTL 才重新请求。
#[derive(Debug, Clone)]
struct ResetCreditDetails {
    available_count: u64,
    expires_at: Vec<u64>,
    checked_at: Instant,
    failed: bool,
}

impl ResetCreditDetails {
    fn matches_count(&self, available_count: u64, now_unix: u64) -> bool {
        let expired = self
            .expires_at
            .iter()
            .filter(|expires| **expires <= now_unix)
            .count() as u64;
        self.available_count.saturating_sub(expired) == available_count
    }

    fn reusable_for(&self, available_count: u64, now_unix: u64, now: Instant) -> bool {
        let age = now.saturating_duration_since(self.checked_at);
        if self.failed {
            return age < RESET_CREDIT_DETAILS_RETRY;
        }
        age < RESET_CREDIT_DETAILS_TTL && self.matches_count(available_count, now_unix)
    }

    fn apply(&self, credits: &mut AccountResetCredits, now_unix: u64) {
        credits.expires_at = self
            .expires_at
            .iter()
            .copied()
            .filter(|expires| *expires > now_unix)
            .collect();
        credits.next_expires_at = credits.expires_at.first().copied();
    }
}

/// 按 ChatGPT 账号保存的重置次数明细，页头与账号面板共用同一份。
static RESET_CREDIT_DETAILS: LazyLock<Mutex<HashMap<String, ResetCreditDetails>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn reset_credit_details_store() -> MutexGuard<'static, HashMap<String, ResetCreditDetails>> {
    RESET_CREDIT_DETAILS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// 用量响应缺少过期明细且仍有剩余次数时，才按缓存规则补查明细接口。
async fn resolve_reset_credit_details<F, Fut>(
    credits: &mut AccountResetCredits,
    cache: &mut Option<ResetCreditDetails>,
    now: Instant,
    now_unix: u64,
    fetch: F,
) where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<Vec<u64>>>,
{
    if credits.available_count == 0 {
        *cache = None;
        return;
    }
    if !credits.expires_at.is_empty() {
        *cache = Some(ResetCreditDetails {
            available_count: credits.available_count,
            expires_at: credits.expires_at.clone(),
            checked_at: now,
            failed: false,
        });
        return;
    }
    if let Some(details) = cache.as_ref()
        && details.reusable_for(credits.available_count, now_unix, now)
    {
        details.apply(credits, now_unix);
        return;
    }
    let details = match fetch().await {
        Some(expires_at) => ResetCreditDetails {
            available_count: credits.available_count,
            expires_at,
            checked_at: now,
            failed: false,
        },
        // 失败时沿用仍与次数吻合的旧明细，重试间隔内不再请求。
        None => ResetCreditDetails {
            available_count: credits.available_count,
            expires_at: cache
                .as_ref()
                .filter(|details| details.matches_count(credits.available_count, now_unix))
                .map(|details| details.expires_at.clone())
                .unwrap_or_default(),
            checked_at: now,
            failed: true,
        },
    };
    details.apply(credits, now_unix);
    *cache = Some(details);
}

#[derive(Debug, Default)]
pub struct AccountUsageCache {
    snapshot: Option<AccountUsageSnapshot>,
    expires_at: Option<Instant>,
    consecutive_failures: u32,
    retry: Option<(Instant, String)>,
    auth_fingerprint_initialized: bool,
    auth_fingerprint: Option<String>,
    auth_generation: u64,
}

impl AccountUsageCache {
    pub async fn fetch(&mut self, codex_home: &Path) -> Result<AccountUsageSnapshot> {
        self.fetch_with_refresh(codex_home, false).await
    }

    pub async fn fetch_with_refresh(
        &mut self,
        codex_home: &Path,
        force_refresh: bool,
    ) -> Result<AccountUsageSnapshot> {
        let bytes = usage_auth_bytes(codex_home).await;
        self.observe_auth_fingerprint(
            bytes
                .as_ref()
                .ok()
                .map(|(_, fingerprint)| fingerprint.clone()),
        );
        let generation = self.auth_generation;
        if force_refresh {
            self.expires_at = None;
        }
        if let Some(cached) = self.cached_result(Instant::now()) {
            return cached.map_err(anyhow::Error::msg);
        }

        let result = match bytes.and_then(|(bytes, _)| parse_official_auth(&bytes)) {
            Ok(auth) => match account_usage_http_client().await {
                Ok(client) => fetch_usage_for_auth(&client, auth).await,
                Err(error) => Err(error),
            },
            Err(error) => Err(error),
        };

        self.observe_auth_fingerprint(
            usage_auth_bytes(codex_home)
                .await
                .ok()
                .map(|(_, fingerprint)| fingerprint),
        );
        if generation != self.auth_generation {
            bail!("官方登录状态已变化，请重新读取额度");
        }
        match result {
            Ok(snapshot) => {
                self.record_success(snapshot.clone(), Instant::now());
                Ok(snapshot)
            }
            Err(error) => {
                self.record_failure(error.to_string(), Instant::now());
                Err(error)
            }
        }
    }

    fn cached_result(
        &self,
        now: Instant,
    ) -> Option<std::result::Result<AccountUsageSnapshot, String>> {
        if self.expires_at.is_some_and(|expires_at| now < expires_at) {
            return self.snapshot.clone().map(Ok);
        }
        if let Some((retry_at, error)) = &self.retry
            && now < *retry_at
        {
            return Some(Err(error.clone()));
        }
        None
    }

    fn record_success(&mut self, snapshot: AccountUsageSnapshot, now: Instant) {
        self.snapshot = Some(snapshot);
        self.expires_at = Some(now + ACCOUNT_USAGE_CACHE_TTL);
        self.consecutive_failures = 0;
        self.retry = None;
    }

    fn record_failure(&mut self, error: String, now: Instant) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.retry = Some((
            now + account_usage_failure_backoff(self.consecutive_failures),
            error,
        ));
    }

    fn observe_auth_fingerprint(&mut self, fingerprint: Option<String>) {
        if !self.auth_fingerprint_initialized {
            self.auth_generation += 1;
            self.auth_fingerprint_initialized = true;
            self.auth_fingerprint = fingerprint;
            return;
        }
        if self.auth_fingerprint == fingerprint {
            return;
        }
        self.auth_fingerprint = fingerprint;
        self.auth_generation += 1;
        self.snapshot = None;
        self.expires_at = None;
        self.consecutive_failures = 0;
        self.retry = None;
    }

    fn valid_weekly_snapshot(&self) -> Option<AccountUsageSnapshot> {
        let snapshot = self.snapshot.as_ref()?;
        let now = unix_timestamp();
        [&snapshot.primary, &snapshot.secondary]
            .into_iter()
            .flatten()
            .find(|window| {
                window.window_minutes == 10080
                    && (0.0..=100.0).contains(&window.used_percent)
                    && window.resets_at.is_some_and(|end| {
                        end > now
                            && snapshot.fetched_at < end
                            && snapshot.fetched_at > end.saturating_sub(604800)
                            && snapshot.fetched_at <= now + 1
                    })
            })?;
        Some(snapshot.clone())
    }
}

pub(crate) async fn query_snapshot(
    cache: &mut AccountUsageCache,
    home: &Path,
    force_refresh: bool,
) -> Value {
    let result = if force_refresh {
        cache.fetch_with_refresh(home, true).await
    } else {
        cache.fetch(home).await
    };
    match result {
        Ok(snapshot) => {
            let mut value = serde_json::to_value(snapshot)
                .expect("account usage snapshots must be JSON-serializable");
            value["status"] = Value::String("ok".into());
            value
        }
        Err(error) => match cache.valid_weekly_snapshot() {
            Some(snapshot) => {
                let mut value =
                    serde_json::to_value(snapshot).expect("serializable usage snapshot");
                value["status"] = Value::String("ok".into());
                value["stale"] = Value::Bool(true);
                value["message"] = Value::String(
                    "额度刷新失败，正在使用本周上次成功获取的数据，统计截止时间保持不变。".into(),
                );
                value
            }
            None => serde_json::json!({"status": "error", "message": error.to_string()}),
        },
    }
}

fn account_usage_client_builder() -> reqwest::ClientBuilder {
    Client::builder()
        .user_agent(format!("Codey/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(ACCOUNT_USAGE_CONNECT_TIMEOUT)
}

async fn account_usage_http_client() -> Result<Client> {
    use crate::system_proxy_client::SystemProxyClient;

    static CLIENT: tokio::sync::OnceCell<SystemProxyClient> = tokio::sync::OnceCell::const_new();
    let client = CLIENT
        .get_or_try_init(|| async {
            tokio::task::spawn_blocking(|| {
                SystemProxyClient::new_blocking(account_usage_client_builder)
            })
            .await
            .context("官方额度网络客户端构建任务异常退出")?
            .context("创建官方额度网络客户端失败")
        })
        .await?;
    Ok(client.current(USAGE_ENDPOINTS[0]).await)
}

fn account_usage_failure_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(3);
    let seconds = ACCOUNT_USAGE_FAILURE_BACKOFF_INITIAL
        .as_secs()
        .saturating_mul(1_u64 << shift)
        .min(ACCOUNT_USAGE_FAILURE_BACKOFF_MAX.as_secs());
    Duration::from_secs(seconds)
}

fn official_account_request(request: RequestBuilder, auth: &OfficialAuth) -> RequestBuilder {
    let mut request = request
        .timeout(Duration::from_secs(8))
        .header(ACCEPT, "application/json")
        .header("user-agent", "codex_cli_rs")
        .bearer_auth(&auth.access_token);
    if let Some(account_id) = auth.account_id.as_deref() {
        request = request.header("chatgpt-account-id", account_id);
    }
    request
}

// shortcut: 账号额度始终按本机 auth.json 的 ChatGPT 登录读取 ChatGPT backend 用量; ceiling: 当前 provider 为账号池型中转时数字不代表实际消耗; replace when: 能从当前 provider 取得该登录账号自己的用量
pub(crate) async fn fetch_usage_for_auth(
    client: &Client,
    auth: OfficialAuth,
) -> Result<AccountUsageSnapshot> {
    let mut last_error = None;

    // 从上次成功的端点开始轮询，失败仍会回退到完整列表，结果不变但稳定
    // 状态下每次刷新只发一个请求。
    let start = LAST_GOOD_USAGE_ENDPOINT.load(std::sync::atomic::Ordering::Relaxed);
    for offset in 0..USAGE_ENDPOINTS.len() {
        let index = (start + offset) % USAGE_ENDPOINTS.len();
        let endpoint = USAGE_ENDPOINTS[index];
        let request = official_account_request(client.get(endpoint), &auth);

        let response = request.send().await.with_context(|| "官方额度请求失败")?;
        let status = response.status();
        if matches!(
            status,
            StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
        ) {
            last_error = Some(format!("官方额度接口返回 {status}"));
            continue;
        }
        if !status.is_success() {
            bail!("官方额度接口返回 {status}");
        }

        let response = crate::http_response::read_bounded_body(
            response,
            MAX_ACCOUNT_USAGE_RESPONSE_BYTES,
            "官方额度响应",
        )
        .await?;
        let payload =
            serde_json::from_slice::<Value>(&response).with_context(|| "官方额度响应格式无效")?;
        LAST_GOOD_USAGE_ENDPOINT.store(index, std::sync::atomic::Ordering::Relaxed);
        let mut snapshot = parse_account_usage(&payload, unix_timestamp())?;
        if let Some(credits) = snapshot.reset_credits.as_mut() {
            let mut details = auth
                .account_id
                .as_ref()
                .and_then(|id| reset_credit_details_store().get(id).cloned());
            resolve_reset_credit_details(
                credits,
                &mut details,
                Instant::now(),
                unix_timestamp(),
                || fetch_reset_credit_expiries(client, &auth, index),
            )
            .await;
            if let Some(id) = auth.account_id.clone() {
                let mut store = reset_credit_details_store();
                match details {
                    Some(details) => store.insert(id, details),
                    None => store.remove(&id),
                };
            }
        }
        snapshot.account_label = auth.account_label;
        return Ok(snapshot);
    }

    bail!(
        "{}",
        last_error.unwrap_or_else(|| "未找到可用的官方额度接口".to_string())
    )
}

/// 重置次数的过期明细只在剩余次数大于零时才补查；请求失败、超时或响应
/// 格式不符都不影响额度快照本身。
async fn fetch_reset_credit_expiries(
    client: &Client,
    auth: &OfficialAuth,
    usage_endpoint_index: usize,
) -> Option<Vec<u64>> {
    let log_failure = |kind: &str, error: String, status: Option<u16>| {
        let mut context = serde_json::json!({ "kind": kind });
        if let Some(status) = status {
            context["status"] = status.into();
        }
        crate::error_log::record_failure(
            "reset_credits_expiry_failed",
            "fetch_reset_credit_expiries",
            error,
            context,
        );
    };
    let base = USAGE_ENDPOINTS[usage_endpoint_index].rsplit_once('/')?.0;
    let endpoint = format!("{base}/rate-limit-reset-credits");
    let request = official_account_request(client.get(&endpoint), auth);
    let response = request
        .send()
        .await
        .map_err(|error| {
            log_failure(
                "request",
                format!("请求额度重置次数明细失败：{}", error.without_url()),
                None,
            );
        })
        .ok()?;
    let status = response.status();
    if !status.is_success() {
        log_failure(
            "http_status",
            format!("额度重置次数明细接口返回 {status}"),
            Some(status.as_u16()),
        );
        return None;
    }
    let body = crate::http_response::read_bounded_body(
        response,
        MAX_ACCOUNT_USAGE_RESPONSE_BYTES,
        "额度重置次数明细响应",
    )
    .await
    .inspect_err(|error| {
        log_failure("body_read", error.to_string(), Some(status.as_u16()));
    })
    .ok()?;
    let payload: Value = serde_json::from_slice(&body)
        .inspect_err(|error| {
            log_failure(
                "json_parse",
                format!("额度重置次数明细响应格式无效：{error}"),
                Some(status.as_u16()),
            );
        })
        .ok()?;
    let now = unix_timestamp();
    reset_credit_expiries(&payload, now).or_else(|| {
        ["rate_limit_reset_credits", "rateLimitResetCredits"]
            .iter()
            .find_map(|key| payload.get(*key))
            .and_then(|summary| reset_credit_expiries(summary, now))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountUsagePreflight {
    Disabled,
    Unavailable {
        reason: &'static str,
        message: &'static str,
    },
    Ready,
}

pub(crate) fn account_usage_preflight(
    show_in_header: bool,
    auth_path: &Path,
) -> AccountUsagePreflight {
    if !show_in_header {
        return AccountUsagePreflight::Disabled;
    }
    match read_official_auth(auth_path) {
        Ok(_) => AccountUsagePreflight::Ready,
        Err(_) => AccountUsagePreflight::Unavailable {
            reason: "chatgpt_login_missing",
            message: "当前没有可用的 ChatGPT 登录",
        },
    }
}

pub(crate) fn read_official_auth(path: &Path) -> Result<OfficialAuth> {
    let bytes = fs::read(path).with_context(|| "未找到 Codex 官方登录信息")?;
    parse_official_auth(&bytes)
}

fn parse_official_auth(bytes: &[u8]) -> Result<OfficialAuth> {
    let value: Value = serde_json::from_slice(bytes).with_context(|| "Codex 登录信息格式无效")?;
    official_auth_from_value(&value)
}

pub(crate) fn account_identity_for_home(home: &Path) -> Result<Value> {
    let mut identity = account_identity(&home.join("auth.json"))?;
    match crate::codex_provider::current_provider(home) {
        Ok(provider) => {
            identity["providerName"] = Value::String(provider.name);
            identity["usesOfficialAccountAuth"] = Value::Bool(provider.official);
        }
        Err(_) => {
            eprintln!("读取账号显示所需的服务商配置失败，保留官方登录身份，服务商信息标为未知");
            identity["providerName"] = Value::Null;
            identity["usesOfficialAccountAuth"] = Value::Null;
        }
    }
    Ok(identity)
}

pub(crate) fn account_identity(path: &Path) -> Result<Value> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(
                serde_json::json!({"status":"ok", "loggedIn":false, "accountLabel":null, "accountEmail":null}),
            );
        }
        Err(error) => return Err(error).context("读取 Codex 官方登录信息失败"),
    };
    let value: Value = serde_json::from_slice(&bytes).context("Codex 登录信息格式无效")?;
    // A local login is usable only when it has the same credentials as account usage.
    let auth = official_auth_from_value(&value).ok();
    let email = auth.as_ref().and_then(|_| {
        ["id_token", "access_token"].iter().find_map(|key| {
            let claims = jwt_claims(value["tokens"][*key].as_str()?)?;
            string_field(&claims, &["email"])
                .or_else(|| string_field(&claims["https://api.openai.com/profile"], &["email"]))
                .filter(|email| !email.is_empty() && email.len() <= 256)
        })
    });
    Ok(serde_json::json!({
        "status": "ok",
        "loggedIn": auth.is_some(),
        "accountLabel": auth.and_then(|auth| auth.account_label),
        "accountEmail": email,
    }))
}

pub(crate) fn official_auth_from_value(value: &Value) -> Result<OfficialAuth> {
    let is_chatgpt = value
        .get("auth_mode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("chatgpt"));
    if !is_chatgpt {
        bail!("当前不是 ChatGPT 官方账号登录");
    }

    let tokens = value
        .get("tokens")
        .and_then(Value::as_object)
        .context("Codex 官方登录令牌缺失")?;
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .context("Codex 官方访问令牌缺失")?
        .to_string();
    let account_id = tokens
        .get("account_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|account_id| !account_id.is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            ["id_token", "access_token"].iter().find_map(|key| {
                tokens
                    .get(*key)
                    .and_then(Value::as_str)
                    .and_then(account_id_from_jwt)
            })
        });

    Ok(OfficialAuth {
        access_token,
        account_id,
        account_label: ["id_token", "access_token"].iter().find_map(|key| {
            tokens
                .get(*key)
                .and_then(Value::as_str)
                .and_then(account_label_from_jwt)
        }),
    })
}

pub(crate) fn jwt_claims(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _signature = parts.next()?;
    if parts.next().is_some() || payload.len() > MAX_JWT_PAYLOAD_ENCODED_BYTES {
        return None;
    }
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| URL_SAFE.decode(payload))
        .ok()?;
    if decoded.len() > MAX_JWT_PAYLOAD_BYTES {
        return None;
    }
    serde_json::from_slice::<Value>(&decoded).ok()
}

pub(crate) fn account_id_from_jwt(token: &str) -> Option<String> {
    account_id_from_claims(&jwt_claims(token)?)
}

fn account_label_from_jwt(token: &str) -> Option<String> {
    let claims = jwt_claims(token)?;
    string_field(&claims, &["email", "preferred_username", "name"])
        .or_else(|| {
            claims
                .get("https://api.openai.com/profile")
                .and_then(|profile| string_field(profile, &["email", "name"]))
        })
        .filter(|label| !label.is_empty() && label.len() <= 256)
}

fn account_id_from_claims(claims: &Value) -> Option<String> {
    let auth_claims = claims.get("https://api.openai.com/auth");
    string_field(
        claims,
        &[
            "chatgpt_account_id",
            "https://api.openai.com/auth.chatgpt_account_id",
        ],
    )
    .or_else(|| auth_claims.and_then(|value| string_field(value, &["chatgpt_account_id"])))
    .or_else(|| organization_account_id(claims))
    .or_else(|| auth_claims.and_then(organization_account_id))
    .filter(|account_id| account_id.len() <= 1024)
}

fn organization_account_id(value: &Value) -> Option<String> {
    value
        .get("organizations")?
        .as_array()?
        .iter()
        .find_map(|organization| string_field(organization, &["id"]))
}

fn parse_account_usage(value: &Value, fetched_at: u64) -> Result<AccountUsageSnapshot> {
    let snapshot = [
        "rate_limits",
        "rateLimits",
        "rate_limit",
        "rateLimit",
        "rate_limit_status",
        "rateLimitStatus",
    ]
    .iter()
    .find_map(|key| value.get(*key))
    .unwrap_or(value);

    let primary = parse_window(
        snapshot,
        &["primary", "primary_window", "primaryWindow"],
        fetched_at,
    );
    let secondary = parse_window(
        snapshot,
        &["secondary", "secondary_window", "secondaryWindow"],
        fetched_at,
    );
    let credits = parse_credits(snapshot).or_else(|| parse_credits(value));
    if primary.is_none() && secondary.is_none() && credits.is_none() {
        bail!("官方额度响应中没有可展示的额度信息");
    }

    let plan_type = string_field(value, &["plan_type", "planType"])
        .or_else(|| string_field(snapshot, &["plan_type", "planType"]));
    let reset_credits = parse_reset_credits(value, fetched_at)
        .or_else(|| parse_reset_credits(snapshot, fetched_at));
    Ok(AccountUsageSnapshot {
        plan_type,
        primary,
        secondary,
        credits,
        reset_credits,
        additional_limits: parse_additional_limits(value, snapshot, fetched_at),
        account_label: None,
        fetched_at,
    })
}

fn parse_reset_credits(value: &Value, fetched_at: u64) -> Option<AccountResetCredits> {
    let summary = ["rate_limit_reset_credits", "rateLimitResetCredits"]
        .iter()
        .find_map(|key| value.get(*key))?;
    let available_count = u64_field(summary, &["available_count", "availableCount"])?;
    let expires_at = reset_credit_expiries(summary, fetched_at).unwrap_or_default();
    Some(AccountResetCredits {
        available_count,
        next_expires_at: expires_at.first().copied(),
        expires_at,
    })
}

/// 明细行里所有未过期的过期时间，升序；已核销或状态不明的行不再参与计算。
/// 没有明细数组时返回 None，表示需要另查明细接口。
fn reset_credit_expiries(summary: &Value, now: u64) -> Option<Vec<u64>> {
    let mut expires_at: Vec<u64> = summary
        .get("credits")
        .and_then(Value::as_array)?
        .iter()
        .filter(|credit| {
            !matches!(
                string_field(credit, &["status"]).as_deref(),
                Some("redeemed") | Some("unknown")
            )
        })
        .filter_map(|credit| {
            ["expires_at", "expiresAt"]
                .iter()
                .find_map(|key| credit.get(*key))
                .and_then(reset_credit_timestamp)
        })
        .filter(|expires_at| *expires_at > now)
        .collect();
    expires_at.sort_unstable();
    Some(expires_at)
}

/// 官方明细接口的过期时间是 RFC3339 字符串，AppServer 明细行是 Unix 秒。
fn reset_credit_timestamp(value: &Value) -> Option<u64> {
    let timestamp = if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        match crate::chrono::DateTime::parse_from_rfc3339(trimmed) {
            Ok(datetime) => datetime.timestamp(),
            Err(_) => trimmed.parse::<f64>().ok()?.round() as i64,
        }
    } else {
        value.as_f64()?.round() as i64
    };
    u64::try_from(timestamp)
        .ok()
        .filter(|timestamp| *timestamp > 0)
        .map(normalize_timestamp)
}

fn parse_additional_limits(
    value: &Value,
    core: &Value,
    fetched_at: u64,
) -> Vec<AccountUsageLimitGroup> {
    let core_id = string_field(core, &["limit_id", "limitId"]);
    let core_name = string_field(core, &["limit_name", "limitName"]);
    value
        .get("additional_rate_limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let limit_name = string_field(entry, &["limit_name"])?;
            let limit_id = string_field(entry, &["limit_id"]);
            if core_id.is_some() && core_id == limit_id || core_name.as_ref() == Some(&limit_name) {
                return None;
            }
            parse_additional_limit(entry, limit_name, limit_id, fetched_at)
        })
        .collect()
}

fn parse_additional_limit(
    entry: &Value,
    limit_name: String,
    limit_id: Option<String>,
    fetched_at: u64,
) -> Option<AccountUsageLimitGroup> {
    let rate_limit = entry.get("rate_limit")?;
    let primary = parse_window(
        rate_limit,
        &["primary", "primary_window", "primaryWindow"],
        fetched_at,
    );
    let secondary = parse_window(
        rate_limit,
        &["secondary", "secondary_window", "secondaryWindow"],
        fetched_at,
    );
    (primary.is_some() || secondary.is_some()).then(|| AccountUsageLimitGroup {
        limit_name,
        limit_id,
        primary,
        secondary,
        blocked: [entry, rate_limit].into_iter().any(|value| {
            ["blocked", "limit_reached", "limitReached"]
                .iter()
                .any(|key| value.get(*key).and_then(Value::as_bool) == Some(true))
        }),
    })
}

fn parse_window(value: &Value, keys: &[&str], fetched_at: u64) -> Option<AccountUsageWindow> {
    let window = keys.iter().find_map(|key| value.get(*key))?;
    let used_percent = number_field(window, &["used_percent", "usedPercent"]).or_else(|| {
        number_field(window, &["remaining_percent", "remainingPercent"])
            .map(|remaining| 100.0 - remaining)
    })?;
    let window_minutes = u64_field(
        window,
        &[
            "window_minutes",
            "windowMinutes",
            "window_duration_mins",
            "windowDurationMins",
        ],
    )
    .or_else(|| {
        u64_field(window, &["limit_window_seconds", "limitWindowSeconds"])
            .map(|seconds| seconds.div_ceil(60))
    })?;
    let resets_at = u64_field(window, &["resets_at", "resetsAt", "reset_at", "resetAt"])
        .map(normalize_timestamp)
        .or_else(|| {
            u64_field(window, &["reset_after_seconds", "resetAfterSeconds"])
                .map(|seconds| fetched_at.saturating_add(seconds))
        });

    Some(AccountUsageWindow {
        used_percent: used_percent.clamp(0.0, 100.0),
        window_minutes,
        resets_at,
    })
}

fn parse_credits(value: &Value) -> Option<AccountCredits> {
    let credits = value.get("credits")?;
    let unlimited = bool_field(credits, &["unlimited"]).unwrap_or(false);
    let balance = string_or_number_field(credits, &["balance"]);
    let has_credits = bool_field(credits, &["has_credits", "hasCredits"])
        .unwrap_or(unlimited || balance.as_deref().is_some_and(|balance| balance != "0"));
    Some(AccountCredits {
        has_credits,
        unlimited,
        balance,
    })
}

fn number_field(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|field| field.as_f64().or_else(|| field.as_str()?.parse().ok()))
    })
}

fn u64_field(value: &Value, keys: &[&str]) -> Option<u64> {
    number_field(value, keys)
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map(|value| value.round() as u64)
}

fn bool_field(value: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_bool))
}

fn string_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
    })
}

fn string_or_number_field(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        let field = value.get(*key)?;
        if let Some(value) = field
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return Some(value.to_string());
        }
        field
            .as_f64()
            .filter(|value| value.is_finite())
            .map(|value| value.to_string())
    })
}

fn normalize_timestamp(timestamp: u64) -> u64 {
    if timestamp > 10_000_000_000 {
        timestamp / 1000
    } else {
        timestamp
    }
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsigned_jwt(payload: Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        format!("{header}.{payload}.signature")
    }

    fn write_chatgpt_auth(path: &Path) {
        fs::write(
            path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"token-value","account_id":"account-value"}}"#,
        )
        .unwrap();
    }

    #[test]
    fn account_identity_returns_local_login_and_reuses_label_priority() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let claims = [
            (
                serde_json::json!({"email":"user@example.com", "preferred_username":"user", "name":"Name"}),
                "user@example.com",
            ),
            (
                serde_json::json!({"preferred_username":"user", "name":"Name"}),
                "user",
            ),
            (serde_json::json!({"name":"Name"}), "Name"),
            (
                serde_json::json!({"https://api.openai.com/profile":{"email":"profile@example.com"}}),
                "profile@example.com",
            ),
        ];
        for (claims, label) in claims {
            let email = if label.contains('@') {
                Some(label)
            } else {
                None
            };
            let auth = serde_json::json!({"auth_mode":"chatgpt", "tokens":{
                "access_token":"token-value", "id_token":unsigned_jwt(claims)
            }});
            fs::write(&path, serde_json::to_vec(&auth).unwrap()).unwrap();
            assert_eq!(
                account_identity(&path).unwrap(),
                serde_json::json!({
                    "status":"ok", "loggedIn":true, "accountLabel":label, "accountEmail":email
                })
            );
        }
    }

    #[test]
    fn account_identity_reports_not_logged_in_without_official_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let expected = serde_json::json!({"status":"ok", "loggedIn":false, "accountLabel":null, "accountEmail":null});
        assert_eq!(account_identity(&path).unwrap(), expected);
        for auth in [
            serde_json::json!({"auth_mode":"apikey", "OPENAI_API_KEY":"key"}),
            serde_json::json!({"auth_mode":"chatgpt", "tokens":{}}),
        ] {
            fs::write(&path, serde_json::to_vec(&auth).unwrap()).unwrap();
            assert_eq!(account_identity(&path).unwrap(), expected);
        }
    }

    #[test]
    fn account_identity_keeps_login_when_label_is_missing() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        write_chatgpt_auth(&path);
        assert_eq!(
            account_identity(&path).unwrap(),
            serde_json::json!({
                "status":"ok", "loggedIn":true, "accountLabel":null, "accountEmail":null
            })
        );
    }

    #[test]
    fn account_identity_reports_invalid_json_instead_of_missing_login() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::write(&path, "{").unwrap();
        assert_eq!(
            account_identity(&path).unwrap_err().to_string(),
            "Codex 登录信息格式无效"
        );
    }

    #[test]
    fn account_identity_exposes_provider_display_name_and_auth_choice() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::write(home.join("config.toml"), "model_provider = 'relay'\ncli_auth_credentials_store = 'file'\n[model_providers.relay]\nname = 'Configured display name'\nbase_url = 'https://example.invalid/v1'\nwire_api = 'responses'\nrequires_openai_auth = false\n").unwrap();
        let third_party = account_identity_for_home(home).unwrap();
        assert_eq!(third_party["providerName"], "Configured display name");
        assert_eq!(third_party["usesOfficialAccountAuth"], false);
        assert_eq!(third_party["loggedIn"], false);
        assert!(third_party["accountEmail"].is_null());
        let auth = serde_json::json!({"auth_mode":"chatgpt","tokens":{
            "access_token":"secret-access-token", "id_token":unsigned_jwt(serde_json::json!({"email":"official@example.com"}))
        }});
        fs::write(home.join("auth.json"), serde_json::to_vec(&auth).unwrap()).unwrap();
        fs::write(
            home.join("config.toml"),
            "cli_auth_credentials_store = 'file'\n",
        )
        .unwrap();
        let official = account_identity_for_home(home).unwrap();
        assert_eq!(official["usesOfficialAccountAuth"], true);
        assert_eq!(official["loggedIn"], true);
        assert_eq!(official["accountEmail"], "official@example.com");
        assert_eq!(official.as_object().unwrap().len(), 6);
        assert!(!official.to_string().contains("secret-access-token"));
    }

    #[test]
    fn account_identity_keeps_auth_fields_when_provider_config_is_invalid() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        fs::write(home.join("config.toml"), "model_provider = [").unwrap();
        for logged_in in [false, true] {
            if logged_in {
                let auth = serde_json::json!({"auth_mode":"chatgpt","tokens":{
                    "access_token":"secret-access-token", "id_token":unsigned_jwt(serde_json::json!({"email":"official@example.com"}))
                }});
                fs::write(home.join("auth.json"), serde_json::to_vec(&auth).unwrap()).unwrap();
            }
            let original = account_identity(&home.join("auth.json")).unwrap();
            let actual = account_identity_for_home(home).unwrap();
            for (key, value) in original.as_object().unwrap() {
                assert_eq!(&actual[key], value);
            }
            assert_eq!(actual["loggedIn"], logged_in);
            assert!(actual["providerName"].is_null());
            assert!(actual["usesOfficialAccountAuth"].is_null());
            assert_eq!(actual.as_object().unwrap().len(), 6);
        }
    }

    #[test]
    fn account_identity_email_does_not_fall_back_to_username_or_expose_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let auth = serde_json::json!({"auth_mode":"chatgpt","tokens":{
            "access_token":"secret-access-token", "id_token":unsigned_jwt(serde_json::json!({
                "preferred_username":"nickname", "https://api.openai.com/profile":{"email":"official@example.com"}
            }))
        }});
        fs::write(&path, serde_json::to_vec(&auth).unwrap()).unwrap();
        let identity = account_identity(&path).unwrap();
        assert_eq!(identity["accountLabel"], "nickname");
        assert_eq!(identity["accountEmail"], "official@example.com");
        assert_eq!(identity["loggedIn"], true);
        assert_eq!(identity.as_object().unwrap().len(), 4);
        assert!(!identity.to_string().contains("secret-access-token"));
    }

    #[test]
    fn account_usage_preflight_allows_fetch_when_chatgpt_login_exists() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        write_chatgpt_auth(&path);

        assert_eq!(
            account_usage_preflight(true, &path),
            AccountUsagePreflight::Ready
        );
    }

    #[test]
    fn account_usage_preflight_is_unavailable_without_chatgpt_login() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("auth.json");
        assert_eq!(
            account_usage_preflight(true, &missing),
            AccountUsagePreflight::Unavailable {
                reason: "chatgpt_login_missing",
                message: "当前没有可用的 ChatGPT 登录",
            }
        );

        let api_key = directory.path().join("api-key-auth.json");
        fs::write(
            &api_key,
            r#"{"auth_mode":"apikey","tokens":{"access_token":"sk-not-chatgpt"}}"#,
        )
        .unwrap();
        assert_eq!(
            account_usage_preflight(true, &api_key),
            AccountUsagePreflight::Unavailable {
                reason: "chatgpt_login_missing",
                message: "当前没有可用的 ChatGPT 登录",
            }
        );

        let refresh_only = directory.path().join("refresh-only-auth.json");
        fs::write(
            &refresh_only,
            r#"{"auth_mode":"chatgpt","tokens":{"refresh_token":"refresh-only"}}"#,
        )
        .unwrap();
        assert_eq!(
            account_usage_preflight(true, &refresh_only),
            AccountUsagePreflight::Unavailable {
                reason: "chatgpt_login_missing",
                message: "当前没有可用的 ChatGPT 登录",
            }
        );
    }

    #[test]
    fn account_usage_preflight_is_disabled_when_header_toggle_is_off() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        write_chatgpt_auth(&path);

        assert_eq!(
            account_usage_preflight(false, &path),
            AccountUsagePreflight::Disabled
        );
        assert_eq!(
            account_usage_preflight(false, &directory.path().join("missing.json")),
            AccountUsagePreflight::Disabled
        );
    }

    fn sample_snapshot() -> AccountUsageSnapshot {
        AccountUsageSnapshot {
            plan_type: Some("plus".to_string()),
            primary: None,
            secondary: None,
            credits: Some(AccountCredits {
                has_credits: true,
                unlimited: false,
                balance: Some("10".to_string()),
            }),
            additional_limits: Vec::new(),
            reset_credits: None,
            account_label: None,
            fetched_at: 1_700_000_000,
        }
    }

    #[test]
    fn successful_snapshots_are_reused_only_within_the_ttl() {
        let started_at = Instant::now();
        let snapshot = sample_snapshot();
        let mut cache = AccountUsageCache::default();
        cache.record_success(snapshot.clone(), started_at);

        assert_eq!(
            cache
                .cached_result(started_at + ACCOUNT_USAGE_CACHE_TTL - Duration::from_millis(1))
                .unwrap()
                .unwrap(),
            snapshot
        );
        assert!(
            cache
                .cached_result(started_at + ACCOUNT_USAGE_CACHE_TTL)
                .is_none()
        );
    }

    #[tokio::test]
    async fn forced_usage_refresh_bypasses_success_and_preserves_failure_backoff() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = AccountUsageCache::default();
        cache.record_success(sample_snapshot(), Instant::now());
        let cached = query_snapshot(&mut cache, directory.path(), false).await;
        assert_eq!(cached["status"], "ok");
        assert_eq!(cached["fetchedAt"], 1_700_000_000_u64);
        // No auth file: a forced refresh must fetch instead of returning the snapshot.
        let failed = query_snapshot(&mut cache, directory.path(), true).await;
        assert_eq!(failed["status"], "error");
        assert!(failed["message"].as_str().unwrap().contains("官方登录信息"));
        assert_eq!(cache.consecutive_failures, 1);
        assert_eq!(
            query_snapshot(&mut cache, directory.path(), true).await,
            failed
        );
        assert_eq!(cache.consecutive_failures, 1);
    }

    #[tokio::test]
    async fn query_snapshot_falls_back_to_valid_weekly_data_when_refresh_fails() {
        let directory = tempfile::tempdir().unwrap();
        let mut cache = AccountUsageCache::default();
        let mut snapshot = sample_snapshot();
        snapshot.fetched_at = unix_timestamp();
        snapshot.primary = Some(AccountUsageWindow {
            used_percent: 40.0,
            window_minutes: 10080,
            resets_at: Some(snapshot.fetched_at + 86400),
        });
        snapshot.secondary = None;
        cache.record_success(snapshot.clone(), Instant::now());
        cache.record_failure("offline".into(), Instant::now());
        let value = query_snapshot(&mut cache, directory.path(), true).await;
        assert_eq!(value["status"], "ok", "{value}");
        assert_eq!(value["stale"], true);
        assert_eq!(value["fetchedAt"], snapshot.fetched_at);
        assert_eq!(value["primary"]["usedPercent"], 40.0);
        assert!(
            value["message"]
                .as_str()
                .unwrap()
                .contains("本周上次成功获取")
        );
    }

    #[test]
    fn valid_weekly_snapshot_rejects_expired_and_invalid_windows() {
        let mut cache = AccountUsageCache::default();
        let mut snapshot = sample_snapshot();
        snapshot.fetched_at = unix_timestamp();
        snapshot.primary = Some(AccountUsageWindow {
            used_percent: 40.0,
            window_minutes: 10080,
            resets_at: Some(snapshot.fetched_at + 86400),
        });
        snapshot.secondary = None;
        cache.record_success(snapshot.clone(), Instant::now());
        assert!(cache.valid_weekly_snapshot().is_some());

        snapshot.primary.as_mut().unwrap().used_percent = 101.0;
        cache.record_success(snapshot.clone(), Instant::now());
        assert!(cache.valid_weekly_snapshot().is_none());

        snapshot.primary.as_mut().unwrap().used_percent = 40.0;
        snapshot.primary.as_mut().unwrap().resets_at = Some(unix_timestamp());
        cache.record_success(snapshot, Instant::now());
        assert!(cache.valid_weekly_snapshot().is_none());
    }

    #[test]
    fn failures_back_off_exponentially_and_success_resets_the_delay() {
        let mut cache = AccountUsageCache::default();
        let mut attempt_at = Instant::now();
        for expected_seconds in [60, 120, 240, 300, 300] {
            cache.record_failure("offline".to_string(), attempt_at);
            assert_eq!(
                cache.retry.as_ref().unwrap().0.duration_since(attempt_at),
                Duration::from_secs(expected_seconds)
            );
            assert_eq!(
                cache
                    .cached_result(attempt_at + Duration::from_secs(expected_seconds - 1))
                    .unwrap()
                    .unwrap_err(),
                "offline"
            );
            attempt_at += Duration::from_secs(expected_seconds);
        }

        cache.record_success(sample_snapshot(), attempt_at);
        assert_eq!(cache.consecutive_failures, 0);
        assert!(cache.retry.is_none());
    }

    #[test]
    fn reads_chatgpt_auth_without_exposing_other_fields() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::write(
            &path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"token-value","account_id":"account-value","refresh_token":"do-not-copy"}}"#,
        )
        .unwrap();

        assert_eq!(
            read_official_auth(&path).unwrap(),
            OfficialAuth {
                access_token: "token-value".into(),
                account_id: Some("account-value".into()),
                account_label: None,
            }
        );
    }

    #[test]
    fn derives_account_id_from_jwt_without_overriding_an_explicit_value() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let id_token = unsigned_jwt(serde_json::json!({
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "account-from-jwt"
            }
        }));
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "access-token",
                    "id_token": id_token
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_official_auth(&path).unwrap().account_id.as_deref(),
            Some("account-from-jwt")
        );

        let explicit = serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": "access-token",
                "account_id": "explicit-account",
                "id_token": unsigned_jwt(serde_json::json!({
                    "chatgpt_account_id": "account-from-jwt"
                }))
            }
        });
        fs::write(&path, serde_json::to_vec(&explicit).unwrap()).unwrap();
        assert_eq!(
            read_official_auth(&path).unwrap().account_id.as_deref(),
            Some("explicit-account")
        );
    }

    #[test]
    fn derives_account_label_from_id_token_email() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": "access-token",
                    "id_token": unsigned_jwt(serde_json::json!({
                        "email": "user@example.com",
                        "https://api.openai.com/auth": {
                            "chatgpt_account_id": "account-from-jwt"
                        }
                    }))
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let auth = read_official_auth(&path).unwrap();
        assert_eq!(auth.account_label.as_deref(), Some("user@example.com"));
        assert_eq!(auth.account_id.as_deref(), Some("account-from-jwt"));
    }

    #[test]
    fn derives_account_id_from_access_token_organization_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        let access_token = unsigned_jwt(serde_json::json!({
            "organizations": [{"id": "organization-account"}]
        }));
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {"access_token": access_token}
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            read_official_auth(&path).unwrap().account_id.as_deref(),
            Some("organization-account")
        );
    }

    #[test]
    fn official_auth_cache_refreshes_when_the_file_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::write(
            &path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"first","account_id":"acct-1"}}"#,
        )
        .unwrap();
        let mut cache = OfficialAuthCache::default();
        let now = Instant::now();
        assert_eq!(cache.read_at(&path, now).unwrap().access_token, "first");

        fs::write(
            &path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"second-token","account_id":"acct-2"}}"#,
        )
        .unwrap();
        assert_eq!(
            cache
                .read_at(&path, now + Duration::from_millis(1))
                .unwrap()
                .access_token,
            "first"
        );

        let refreshed = cache
            .read_at(&path, now + OFFICIAL_AUTH_REVALIDATE_TTL)
            .unwrap();
        assert_eq!(refreshed.access_token, "second-token");
        assert_eq!(refreshed.account_id.as_deref(), Some("acct-2"));
    }

    #[test]
    fn official_auth_cache_does_not_serve_a_removed_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("auth.json");
        fs::write(
            &path,
            r#"{"auth_mode":"chatgpt","tokens":{"access_token":"first"}}"#,
        )
        .unwrap();
        let mut cache = OfficialAuthCache::default();
        let now = Instant::now();
        assert_eq!(cache.read_at(&path, now).unwrap().access_token, "first");

        fs::remove_file(&path).unwrap();
        assert!(
            cache
                .read_at(&path, now + OFFICIAL_AUTH_REVALIDATE_TTL)
                .is_err()
        );
    }

    #[test]
    fn usage_cache_clears_backoff_when_auth_changes() {
        let started_at = Instant::now();
        let mut cache = AccountUsageCache::default();
        let first = crate::fs_util::sha256_hex(b"first");
        let second = crate::fs_util::sha256_hex(b"other");
        cache.observe_auth_fingerprint(Some(first.clone()));
        cache.record_failure("expired token".to_string(), started_at);
        assert!(
            cache
                .cached_result(started_at + Duration::from_secs(1))
                .is_some()
        );

        cache.observe_auth_fingerprint(Some(first));
        assert!(cache.retry.is_some());
        cache.observe_auth_fingerprint(Some(second));
        assert!(cache.retry.is_none());
        assert_eq!(cache.consecutive_failures, 0);
        assert!(
            cache
                .cached_result(started_at + Duration::from_secs(1))
                .is_none()
        );
    }

    #[tokio::test]
    async fn account_usage_same_size_switch_discards_cached_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        fs::write(&path, b"first").unwrap();
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let mut cache = AccountUsageCache::default();
        assert_eq!(
            query_snapshot(&mut cache, dir.path(), false).await["status"],
            "error"
        );
        cache.record_success(sample_snapshot(), Instant::now());
        fs::write(&path, b"other").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let value = query_snapshot(&mut cache, dir.path(), false).await;
        assert_eq!(value["status"], "error");
        assert!(cache.snapshot.is_none());
    }

    #[test]
    fn parses_official_rate_limit_snapshot() {
        let value = serde_json::json!({
            "rate_limits": {
                "primary": {
                    "used_percent": 15.0,
                    "window_minutes": 300,
                    "resets_at": 1_800_000_000
                },
                "secondary": {
                    "used_percent": 33.0,
                    "window_minutes": 10_080,
                    "resets_at": 1_800_500_000
                },
                "credits": {
                    "has_credits": false,
                    "unlimited": false,
                    "balance": "0"
                },
                "plan_type": "pro"
            }
        });

        let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
        assert_eq!(snapshot.plan_type.as_deref(), Some("pro"));
        assert_eq!(snapshot.primary.unwrap().used_percent, 15.0);
        assert_eq!(snapshot.secondary.unwrap().window_minutes, 10_080);
        assert_eq!(snapshot.credits.unwrap().balance.as_deref(), Some("0"));
    }

    #[test]
    fn parses_rate_limit_status_detail_windows() {
        let value = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {
                    "used_percent": 42.5,
                    "limit_window_seconds": 18_000,
                    "reset_after_seconds": 600
                },
                "secondary_window": {
                    "remaining_percent": 72,
                    "limit_window_seconds": 604_800,
                    "reset_after_seconds": 86_400
                }
            }
        });

        let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
        assert_eq!(snapshot.primary.unwrap().window_minutes, 300);
        let secondary = snapshot.secondary.unwrap();
        assert_eq!(secondary.used_percent, 28.0);
        assert_eq!(secondary.resets_at, Some(1_700_086_400));
    }

    #[test]
    fn parses_reset_credit_count_and_nearest_expiry() {
        let now = 1_700_000_000;
        for (summary_key, count_key, expiry_key, expiry) in [
            (
                "rate_limit_reset_credits",
                "available_count",
                "expires_at",
                serde_json::json!("2023-11-14T22:15:00Z"),
            ),
            (
                "rateLimitResetCredits",
                "availableCount",
                "expiresAt",
                serde_json::json!(1_700_000_100_u64),
            ),
            (
                "rateLimitResetCredits",
                "availableCount",
                "expiresAt",
                serde_json::json!(1_700_000_100_000_u64),
            ),
        ] {
            for nested in [false, true] {
                let mut value = serde_json::json!({
                    "rate_limits": {"primary": {"used_percent": 15.0, "window_minutes": 300}}
                });
                let summary = serde_json::json!({
                    count_key: 2,
                    "credits": [
                        {"status": "available", expiry_key: expiry},
                        {"status": "available", "expires_at": now + 200},
                        {"status": "redeemed", "expires_at": now + 1},
                        {"status": "unknown", "expires_at": now + 2},
                        {"status": "available", "expires_at": now - 1},
                        {"status": "available", "expires_at": now},
                        {"status": "available", "expires_at": null}
                    ]
                });
                if nested {
                    value["rate_limits"][summary_key] = summary;
                } else {
                    value[summary_key] = summary;
                }
                let snapshot = parse_account_usage(&value, now).unwrap();
                assert_eq!(
                    snapshot.reset_credits,
                    Some(AccountResetCredits {
                        available_count: 2,
                        next_expires_at: Some(now + 100),
                        expires_at: vec![now + 100, now + 200],
                    })
                );
                let encoded = serde_json::to_value(snapshot).unwrap();
                assert_eq!(
                    encoded,
                    serde_json::json!({
                        "primary": {"usedPercent": 15.0, "windowMinutes": 300},
                        "resetCredits": {"availableCount": 2, "nextExpiresAt": now + 100, "expiresAt": [now + 100, now + 200]},
                        "fetchedAt": now
                    })
                );
            }
        }
    }

    #[test]
    fn reset_credits_without_expiry_serialize_only_the_count() {
        for count in [0, 2] {
            let value = serde_json::json!({
                "primary": {"used_percent": 15.0, "window_minutes": 300},
                "rate_limit_reset_credits": {"available_count": count}
            });
            let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
            assert_eq!(
                serde_json::to_value(snapshot).unwrap(),
                serde_json::json!({
                    "primary": {"usedPercent": 15.0, "windowMinutes": 300},
                    "resetCredits": {"availableCount": count},
                    "fetchedAt": 1_700_000_000_u64
                })
            );
        }
    }

    #[test]
    fn parses_named_additional_limits_and_serializes_camel_case_fields() {
        let value = serde_json::json!({
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": {"used_percent": 10, "limit_window_seconds": 18000}
            },
            "additional_rate_limits": [
                {
                    "limit_name": "  Weekly model  ",
                    "limit_id": "weekly-model",
                    "rate_limit": {
                        "secondary_window": {
                            "remaining_percent": 75,
                            "limit_window_seconds": 604800,
                            "reset_at": 1800000000000_u64
                        }
                    }
                },
                {
                    "limit_name": "Blocked model",
                    "rate_limit": {
                        "limit_reached": true,
                        "primary_window": {
                            "used_percent": 110,
                            "limit_window_seconds": 61,
                            "reset_after_seconds": 600
                        }
                    }
                }
            ]
        });
        let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
        assert_eq!(snapshot.additional_limits.len(), 2);
        assert_eq!(snapshot.additional_limits[0].limit_name, "Weekly model");
        assert!(snapshot.additional_limits[0].primary.is_none());
        assert!(snapshot.additional_limits[1].blocked);
        assert_eq!(
            serde_json::to_value(snapshot).unwrap(),
            serde_json::json!({
                "planType": "plus",
                "primary": {"usedPercent": 10.0, "windowMinutes": 300},
                "fetchedAt": 1700000000,
                "additionalLimits": [
                    {
                        "limitName": "Weekly model",
                        "limitId": "weekly-model",
                        "secondary": {
                            "usedPercent": 25.0,
                            "windowMinutes": 10080,
                            "resetsAt": 1800000000
                        },
                        "blocked": false
                    },
                    {
                        "limitName": "Blocked model",
                        "primary": {
                            "usedPercent": 100.0,
                            "windowMinutes": 2,
                            "resetsAt": 1700000600
                        },
                        "blocked": true
                    }
                ]
            })
        );
    }

    fn reset_credits(available_count: u64) -> AccountResetCredits {
        AccountResetCredits {
            available_count,
            next_expires_at: None,
            expires_at: Vec::new(),
        }
    }

    #[tokio::test]
    async fn reset_credit_details_are_fetched_once_while_the_count_matches() {
        let fetches = std::cell::Cell::new(0);
        let fetch = || {
            fetches.set(fetches.get() + 1);
            async { Some(vec![2_000, 3_000]) }
        };
        let started = Instant::now();
        let mut cache = None;

        let mut credits = reset_credits(2);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 1_000, fetch).await;
        assert_eq!(credits.expires_at, vec![2_000, 3_000]);
        assert_eq!(credits.next_expires_at, Some(2_000));

        // 次数不变的后续轮询直接复用明细。
        let mut credits = reset_credits(2);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 1_500, fetch).await;
        assert_eq!(credits.expires_at, vec![2_000, 3_000]);

        // 一次自然过期后次数减一，与缓存推算一致，仍不请求。
        let mut credits = reset_credits(1);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 2_500, fetch).await;
        assert_eq!(credits.expires_at, vec![3_000]);
        assert_eq!(fetches.get(), 1);

        // 次数对不上（核销或新发放）时重新请求。
        let mut credits = reset_credits(3);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 2_500, fetch).await;
        assert_eq!(fetches.get(), 2);

        // 超过 TTL 也重新请求。
        let mut credits = reset_credits(2);
        resolve_reset_credit_details(
            &mut credits,
            &mut cache,
            started + RESET_CREDIT_DETAILS_TTL,
            1_000,
            fetch,
        )
        .await;
        assert_eq!(fetches.get(), 3);
    }

    #[tokio::test]
    async fn failed_reset_credit_details_wait_before_retrying() {
        let fetches = std::cell::Cell::new(0);
        let fetch = || {
            fetches.set(fetches.get() + 1);
            async { None }
        };
        let checked_at = Instant::now();
        let started = checked_at + RESET_CREDIT_DETAILS_TTL;
        let mut cache = Some(ResetCreditDetails {
            available_count: 2,
            expires_at: vec![2_000, 3_000],
            checked_at,
            failed: false,
        });

        let mut credits = reset_credits(2);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 1_000, fetch).await;
        assert_eq!(fetches.get(), 1);
        assert_eq!(
            credits.expires_at,
            vec![2_000, 3_000],
            "keeps matching stale details"
        );

        let mut credits = reset_credits(5);
        resolve_reset_credit_details(&mut credits, &mut cache, started, 1_000, fetch).await;
        assert_eq!(fetches.get(), 1, "no retry inside the retry window");

        let mut credits = reset_credits(5);
        resolve_reset_credit_details(
            &mut credits,
            &mut cache,
            started + RESET_CREDIT_DETAILS_RETRY,
            1_000,
            fetch,
        )
        .await;
        assert_eq!(fetches.get(), 2);
        assert!(credits.expires_at.is_empty());
    }

    #[tokio::test]
    async fn reset_credit_details_from_the_usage_response_skip_the_detail_request() {
        let mut cache = None;
        let mut credits = AccountResetCredits {
            available_count: 1,
            next_expires_at: Some(2_000),
            expires_at: vec![2_000],
        };
        resolve_reset_credit_details(&mut credits, &mut cache, Instant::now(), 1_000, || async {
            panic!("usage response already carries the expiries")
        })
        .await;
        assert_eq!(cache.unwrap().expires_at, vec![2_000]);

        let mut cache = None;
        let mut credits = reset_credits(0);
        resolve_reset_credit_details(&mut credits, &mut cache, Instant::now(), 1_000, || async {
            panic!("no remaining credits need no details")
        })
        .await;
        assert!(cache.is_none());
    }

    #[test]
    fn skips_invalid_additional_limits_and_explicit_core_duplicates() {
        let core = serde_json::json!({
            "limit_id": "core-id",
            "limit_name": "Core",
            "primary_window": {"used_percent": 10, "window_minutes": 300}
        });
        let value = serde_json::json!({
            "rate_limit": core,
            "additional_rate_limits": [
                {"limit_name": "  ", "rate_limit": core},
                {"rate_limit": core},
                {"limit_name": "Missing rate limit"},
                {"limit_name": "No windows", "rate_limit": {}},
                {"limit_name": "Invalid window", "rate_limit": {
                    "primary_window": {"used_percent": 20}
                }},
                {"limit_name": " Core ", "rate_limit": core},
                {"limit_name": "Alias", "limit_id": "core-id", "rate_limit": core},
                {"limit_name": "Distinct", "rate_limit": core, "blocked": true}
            ]
        });
        let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
        assert_eq!(snapshot.additional_limits.len(), 1);
        let group = &snapshot.additional_limits[0];
        assert_eq!(group.limit_name, "Distinct");
        assert_eq!(group.primary, snapshot.primary);
        assert!(group.blocked);

        let mut without_additional = value.clone();
        without_additional["additional_rate_limits"] =
            value["additional_rate_limits"].as_array().unwrap()[..7]
                .to_vec()
                .into();
        let snapshot = parse_account_usage(&without_additional, 1_700_000_000).unwrap();
        assert!(snapshot.additional_limits.is_empty());
        assert!(
            serde_json::to_value(snapshot)
                .unwrap()
                .get("additionalLimits")
                .is_none()
        );
    }

    #[test]
    fn additional_limits_do_not_replace_the_core_anchor() {
        let value = serde_json::json!({
            "additional_rate_limits": [{
                "limit_name": "Weekly",
                "rate_limit": {
                    "secondary_window": {"used_percent": 20, "window_minutes": 10080}
                }
            }]
        });
        assert_eq!(
            parse_account_usage(&value, 1_700_000_000)
                .unwrap_err()
                .to_string(),
            "官方额度响应中没有可展示的额度信息"
        );
    }

    #[test]
    fn parses_app_server_window_duration_fields() {
        let value = serde_json::json!({
            "rateLimits": {
                "primary": {
                    "usedPercent": 25,
                    "windowDurationMins": 300,
                    "resetsAt": 1_800_000_000
                },
                "secondary": {
                    "usedPercent": 50,
                    "windowDurationMins": 10_080,
                    "resetsAt": 1_800_500_000
                },
                "planType": "plus"
            }
        });

        let snapshot = parse_account_usage(&value, 1_700_000_000).unwrap();
        assert_eq!(snapshot.plan_type.as_deref(), Some("plus"));
        assert_eq!(snapshot.primary.unwrap().window_minutes, 300);
        assert_eq!(snapshot.secondary.unwrap().window_minutes, 10_080);
    }
}
