use super::*;
use crate::official_accounts::{
    OfficialAccountStore,
    oauth::{self, LoginPhase},
};
use anyhow::Context;

impl AppState {
    pub(crate) fn official_accounts(&self) -> OfficialAccountStore {
        OfficialAccountStore::new(self.store.path().parent().unwrap_or_else(|| Path::new(".")))
    }

    pub(crate) fn sync_official_accounts_at_startup(&self, home: &Path) -> anyhow::Result<()> {
        self.official_accounts().sync_from_codex(home)
    }
}

pub(super) async fn invoke(
    state: &Arc<AppState>,
    command: &str,
    args: &Value,
    home: &Path,
) -> Result<Value, String> {
    match command {
        "start_official_account_login" => start_login(state).await,
        "submit_official_account_login_callback" => {
            submit_login_callback(
                state,
                &string_argument(args, "loginId")?,
                &string_argument(args, "callbackUrl")?,
                home,
            )
            .await
        }
        "poll_official_account_login" => {
            poll_login(state, &string_argument(args, "loginId")?, home).await
        }
        "cancel_official_account_login" => {
            let id = string_argument(args, "loginId")?;
            let mut logins = state.official_account_logins.lock().await;
            if logins.was_committed(&id) {
                return Err("登录已写入官方账号库，无法取消".into());
            }
            logins.cancel(&id).await;
            Ok(json!({"status":"ok"}))
        }
        "query_official_account_usage" => Ok(query_usage(state, args, home)
            .await
            .unwrap_or_else(|message| json!({"status":"error","message":message}))),
        "query_official_account_subscription" => {
            query_subscription(state, string_argument(args, "accountId")?).await
        }
        "store_official_account_usage" => store_usage(state, args, home).await,
        "set_default_official_account" => {
            switch_account(state, &string_argument(args, "accountId")?, home).await
        }
        "import_official_account_credential" => {
            let input = string_argument(args, "credential")?;
            let account = oauth::import_credential(
                &state
                    .http_client()
                    .await?
                    .current("https://auth.openai.com/oauth/token")
                    .await,
                &input,
            )
            .await
            .map_err(|e| e.to_string())?;
            let _guard = state.official_account_lock.lock().await;
            add_account(state, account, home)
        }
        _ => {
            let _guard = state.official_account_lock.lock().await;
            invoke_local(state, command, args, home).map_err(|e| e.to_string())
        }
    }
}

fn invoke_local(
    state: &AppState,
    command: &str,
    args: &Value,
    home: &Path,
) -> anyhow::Result<Value> {
    let store = state.official_accounts();
    match command {
        "list_official_accounts" => {
            store.sync_from_codex(home)?;
            store.payload(home)
        }
        "export_official_account_credential" => {
            let id = string_argument(args, "accountId").map_err(anyhow::Error::msg)?;
            let id = id.trim();
            if crate::official_accounts::current_id(home)?.as_deref() == Some(id) {
                store.sync_from_codex(home)?;
            }
            let account = store
                .get(id)?
                .with_context(|| format!("找不到要导出的官方账号：{id}"))?;
            let content = serde_json::to_string_pretty(&account.export_credential())?;
            anyhow::ensure!(
                content.len() <= crate::official_accounts::MAX_MANUAL_CREDENTIAL_BYTES,
                "账号凭据超过现有手动导入的大小上限，无法生成可导入的 JSON"
            );
            Ok(json!({"status":"ok","fileName":account.export_file_name(),"content":content}))
        }
        "import_current_codex_login" => {
            let account = store.import_current(home)?;
            let mut payload = store.payload(home)?;
            payload["accountId"] = json!(account.id);
            Ok(payload)
        }
        "remove_official_account" => {
            let id = string_argument(args, "accountId").map_err(anyhow::Error::msg)?;
            store.remove(&id)?;
            store.payload(home)
        }
        _ => anyhow::bail!("未知官方账号命令"),
    }
}

fn add_account(
    state: &AppState,
    account: crate::official_accounts::Account,
    home: &Path,
) -> Result<Value, String> {
    let store = state.official_accounts();
    let account = store.upsert(account).map_err(|e| e.to_string())?;
    added_account_payload(&store, &account.id, home)
}

fn added_account_payload(
    store: &OfficialAccountStore,
    id: &str,
    home: &Path,
) -> Result<Value, String> {
    let mut payload = store.payload(home).map_err(|e| e.to_string())?;
    payload["accountId"] = json!(id);
    Ok(payload)
}

async fn start_login(state: &Arc<AppState>) -> Result<Value, String> {
    let mut logins = state.official_account_logins.lock().await;
    logins.cancel_all().await;
    let session = oauth::start_login(
        state
            .http_client()
            .await?
            .current("https://auth.openai.com/oauth/token")
            .await,
    )
    .await
    .map_err(|e| e.to_string())?;
    let auth_url = session.auth_url.clone();
    let callback_listening = session.callback_listening;
    let callback_error = session.callback_error.clone();
    let login_id = crate::uuid::Uuid::new_v4().to_string();
    logins.insert(login_id.clone(), session);
    drop(logins);
    let url = auth_url.clone();
    let browser_opened = tokio::task::spawn_blocking(move || open_browser(&url))
        .await
        .map_err(|_| "打开浏览器任务异常退出")?;
    Ok(
        json!({"status":"wait","loginId":login_id,"authUrl":auth_url,"browserOpened":browser_opened,
            "callbackListening":callback_listening,"callbackError":callback_error}),
    )
}

fn open_browser(url: &str) -> bool {
    #[cfg(windows)]
    let result = std::process::Command::new("rundll32.exe")
        .args(["url.dll,FileProtocolHandler", url])
        .spawn();
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    match result {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(error) => {
            eprintln!("打开官方账号登录浏览器失败，请使用返回的授权地址：{error}");
            false
        }
    }
}

async fn poll_login(state: &Arc<AppState>, id: &str, home: &Path) -> Result<Value, String> {
    let phase = {
        let mut logins = state.official_account_logins.lock().await;
        logins.remove_expired().await;
        let Some(session) = logins.get(id) else {
            return Ok(expired_login());
        };
        let phase = session.phase();
        if matches!(phase, LoginPhase::Failed(_)) {
            logins.cancel(id).await;
        }
        phase
    };
    match phase {
        LoginPhase::Waiting | LoginPhase::Exchanging => Ok(json!({"status":"wait"})),
        LoginPhase::Failed(message) => Ok(json!({"status":"failed","message":message})),
        LoginPhase::Completed(account) => Ok(persist_login(state, id, *account, home)
            .await?
            .unwrap_or_else(expired_login)),
    }
}

fn expired_login() -> Value {
    json!({"status":"expired","message":LOGIN_EXPIRED})
}

const LOGIN_EXPIRED: &str = "登录已过期或已取消，请重新添加账号";

async fn submit_login_callback(
    state: &Arc<AppState>,
    id: &str,
    callback_url: &str,
    home: &Path,
) -> Result<Value, String> {
    let exchange = {
        let mut logins = state.official_account_logins.lock().await;
        logins.remove_expired().await;
        let session = logins.get_mut(id).ok_or(LOGIN_EXPIRED)?;
        session
            .claim_manual_callback(callback_url)
            .await
            .map_err(|e| e.to_string())?
    };
    let account = exchange.await.map_err(|e| e.to_string())?;
    persist_login(state, id, account, home)
        .await?
        .ok_or_else(|| LOGIN_EXPIRED.into())
}

async fn persist_login(
    state: &AppState,
    id: &str,
    account: crate::official_accounts::Account,
    home: &Path,
) -> Result<Option<Value>, String> {
    // Cancel can remove the session while this command waits for the store.
    // Hold the session lock from the final check through the credential write.
    let _store_guard = state.official_account_lock.lock().await;
    let mut logins = state.official_account_logins.lock().await;
    logins.remove_expired().await;
    if logins.get(id).is_none() {
        return Ok(None);
    }
    let store = state.official_accounts();
    let saved = store.upsert(account).map_err(|e| e.to_string());
    let account = match saved {
        Ok(account) => account,
        Err(error) => {
            logins.cancel(id).await;
            return Err(error);
        }
    };
    logins.mark_committed(id).await;
    drop(logins);
    added_account_payload(&store, &account.id, home).map(Some)
}

pub(super) async fn switch_account(
    state: &Arc<AppState>,
    id: &str,
    home: &Path,
) -> Result<Value, String> {
    let lock = state.official_account_usage.lock().await.refresh_lock(id);
    let _switch = lock.lock().await;
    let _config_guard = state.config_write_lock.lock().await;
    let _account_guard = state.official_account_lock.lock().await;
    let mut config = state.config.read().await.clone();
    let channel_id = format!("official:{id}");
    crate::channels::require_switch_model(home, &config, &channel_id)
        .map_err(|error| error.to_string())?;
    crate::channels::record_selection(home, &mut config, Some(channel_id))
        .map_err(|error| error.to_string())?;
    config.settings_revision = config.settings_revision.saturating_add(1);
    let store = state.official_accounts();
    let payload = store
        .activate(home, id, || {
            config.attach_current_provider_snapshot(
                codex_provider::current_provider_snapshot_for_config(home, &config)?,
            );
            let mut payload = store.payload(home)?;
            payload["accountId"] = json!(id);
            payload["restartRequired"] = json!(true);
            payload["settingsRevision"] = json!(config.settings_revision);
            state.store.save(&config)?;
            Ok(payload)
        })
        .map_err(|e| format!("{e:#}"))?;
    let mut current = state.config.write().await;
    *current = config;
    super::config_apply::supersede_running(state);
    Ok(payload)
}

// 面板先查额度并同步凭据。订阅查询只读，接口拒绝访问也不标记账号失效。
async fn query_subscription(state: &AppState, id: String) -> Result<Value, String> {
    let store = state.official_accounts();
    let account = tokio::task::spawn_blocking(move || store.get(&id))
        .await
        .map_err(|_| "读取官方账号任务异常退出")?
        .map_err(|_| "读取官方账号失败")?
        .ok_or("找不到官方账号")?;
    if account.invalid {
        return Err("官方账号已失效，请重新添加账号".into());
    }
    let auth = account_usage::official_auth_from_value(&account.auth).map_err(|e| e.to_string())?;
    let expires_at = account_usage::query_subscription_expiry(state.http_client().await?, &auth)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({"status":"ok","subscriptionExpiresAt":expires_at}))
}

async fn query_usage(state: &Arc<AppState>, args: &Value, home: &Path) -> Result<Value, String> {
    let client = state.http_client().await?;
    let exchange = client.current(oauth::OAUTH_TOKEN_URL).await;
    query_usage_with(state, args, home, &exchange, |auth| async move {
        account_usage::fetch_usage_for_auth(
            &client
                .current("https://chatgpt.com/backend-api/wham/usage")
                .await,
            auth,
        )
        .await
    })
    .await
}

async fn query_usage_with<F, Fut>(
    state: &Arc<AppState>,
    args: &Value,
    home: &Path,
    exchange: &dyn oauth::TokenExchange,
    fetch: F,
) -> Result<Value, String>
where
    F: FnOnce(account_usage::OfficialAuth) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<account_usage::AccountUsageSnapshot>>,
{
    let force = optional_argument::<bool>(args, "forceRefresh")?.unwrap_or(false);
    let store = state.official_accounts();
    let id = usage_account_id(args, home)?;
    let lock = state.official_account_usage.lock().await.refresh_lock(&id);
    let mut previous = lock.lock().await;
    let request = {
        let guard = state.official_account_lock.lock().await;
        store.sync_from_codex(home).map_err(|e| e.to_string())?;
        let mut account = store
            .get(&id)
            .map_err(|e| e.to_string())?
            .ok_or("找不到官方账号")?;
        if !force && let Some(cached) = state.official_account_usage.lock().await.cached(&account) {
            return Ok(cached);
        }
        if crate::official_accounts::auth_account_id(home)
            .map_err(|e| e.to_string())?
            .as_deref()
            != Some(&id)
        {
            if account.invalid {
                return Err("官方账号已失效，请重新添加账号".into());
            }
            if oauth::needs_refresh(&account) {
                if let Some((_, result)) = previous
                    .as_ref()
                    .filter(|(generation, _)| generation == &account.generation)
                {
                    result.clone()?;
                } else {
                    drop(guard);
                    let generation = account.generation.clone();
                    let result = refresh_stored(state, home, account, exchange)
                        .await
                        .map_err(|error| error.to_string());
                    *previous = Some(match &result {
                        Ok(updated) => (updated.generation.clone(), Ok(())),
                        Err(error) => (generation, Err(error.clone())),
                    });
                    account = result?;
                }
            }
        }
        state
            .official_account_usage
            .lock()
            .await
            .begin(&account)
            .map_err(|e| e.to_string())?
    };
    drop(previous);
    drop(lock);
    let snapshot = fetch(request.auth.clone())
        .await
        .map_err(|e| e.to_string())?;
    let _guard = state.official_account_lock.lock().await;
    store.sync_from_codex(home).map_err(|e| e.to_string())?;
    state
        .official_account_usage
        .lock()
        .await
        .complete(&store, &request, snapshot)
        .map_err(|e| e.to_string())
}

async fn refresh_stored(
    state: &AppState,
    home: &Path,
    mut account: crate::official_accounts::Account,
    exchange: &dyn oauth::TokenExchange,
) -> anyhow::Result<crate::official_accounts::Account> {
    let result = oauth::refresh(exchange, &mut account).await;
    let _guard = state.official_account_lock.lock().await;
    let store = state.official_accounts();
    let stored = store
        .get(&account.id)?
        .context("官方账号已删除，忽略刷新结果")?;
    anyhow::ensure!(
        stored.generation == account.generation
            && crate::official_accounts::auth_account_id(home)?.as_deref() != Some(&account.id),
        "官方账号凭据已变化，忽略刷新结果"
    );
    account.plan_type = stored.plan_type;
    if let Err(error) = result {
        if error.is::<oauth::RefreshRejected>() {
            account.invalid = true;
            store.save_credentials(account)?;
        }
        return Err(error);
    }
    store.save_credentials(account)
}

fn usage_account_id(args: &Value, home: &Path) -> Result<String, String> {
    optional_argument::<String>(args, "accountId")?
        .or(crate::official_accounts::current_id(home).map_err(|e| e.to_string())?)
        .ok_or_else(|| "当前没有可用的官方账号".into())
}

pub(super) async fn store_usage(
    state: &AppState,
    args: &Value,
    home: &Path,
) -> Result<Value, String> {
    let generation = argument::<u64>(args, "authGeneration")?;
    let snapshot = argument::<account_usage::AccountUsageSnapshot>(args, "snapshot")?;
    let _guard = state.official_account_lock.lock().await;
    let store = state.official_accounts();
    store.sync_from_codex(home).map_err(|e| e.to_string())?;
    let account = store
        .get(&usage_account_id(args, home)?)
        .map_err(|e| e.to_string())?
        .ok_or("找不到官方账号")?;
    state
        .official_account_usage
        .lock()
        .await
        .store_displayed(&account, generation, snapshot)
        .map_err(|e| e.to_string())?;
    Ok(json!({"status":"ok"}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::official_accounts::Account;

    struct CallbackExchange(std::sync::atomic::AtomicUsize);

    struct RefreshExchange {
        calls: std::sync::atomic::AtomicUsize,
        response: &'static str,
    }

    #[async_trait::async_trait]
    impl oauth::TokenExchange for RefreshExchange {
        async fn exchange(&self, grant: Value) -> anyhow::Result<Value> {
            assert_eq!(grant["grant_type"], "refresh_token");
            assert_eq!(grant["refresh_token"], "old-refresh");
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::task::yield_now().await;
            match self.response {
                "invalid_grant" => Err(oauth::RefreshRejected.into()),
                "offline" => anyhow::bail!("网络不可用"),
                _ => Ok(
                    json!({"access_token":"new-access", "refresh_token":"new-refresh", "expires_in":3600}),
                ),
            }
        }
    }

    #[tokio::test]
    async fn official_accounts_refresh_before_usage_and_share_exchange() {
        use base64::Engine;
        let (_dir, home, state, current) = fixture();
        let store = state.official_accounts();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"exp":crate::official_accounts::unix_timestamp()+60}).to_string());
        let account = store.upsert(Account::from_auth(json!({"auth_mode":"chatgpt", "tokens":{"account_id":"other","access_token":format!("a.{claims}.c"),"refresh_token":"old-refresh"}})).unwrap()).unwrap();
        let args = json!({"accountId":account.id});
        let exchange = RefreshExchange {
            calls: Default::default(),
            response: "ok",
        };
        let fetch = |auth: account_usage::OfficialAuth| {
            let saved = store.get(&account.id).unwrap().unwrap();
            assert_eq!(auth.access_token, "new-access");
            assert_eq!(saved.auth["tokens"]["refresh_token"], "new-refresh");
            async { anyhow::bail!("模拟额度响应") }
        };
        let (first, second) = tokio::join!(
            query_usage_with(&state, &args, &home, &exchange, fetch),
            query_usage_with(&state, &args, &home, &exchange, fetch)
        );
        assert_eq!(first.unwrap_err(), "模拟额度响应");
        assert_eq!(second.unwrap_err(), "模拟额度响应");
        let mut auth = store.get(&current).unwrap().unwrap().auth;
        auth["expires_at"] = json!(1);
        let bytes = serde_json::to_vec(&auth).unwrap();
        std::fs::write(home.join("auth.json"), &bytes).unwrap();
        let result = query_usage_with(
            &state,
            &json!({"accountId":current}),
            &home,
            &exchange,
            |auth| async move {
                assert_eq!(auth.access_token, "secret-access");
                anyhow::bail!("当前账号额度响应")
            },
        )
        .await;
        assert_eq!(result.unwrap_err(), "当前账号额度响应");
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), bytes);
        assert_eq!(exchange.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn official_accounts_refresh_failure_and_replacement() {
        let (_dir, home, state, _) = fixture();
        let store = state.official_accounts();
        for response in ["offline", "invalid_grant"] {
            let account = store.upsert(Account::from_auth(json!({"auth_mode":"chatgpt", "tokens":{"account_id":response,"access_token":"old","refresh_token":"old-refresh","expires_at":1}})).unwrap()).unwrap();
            let exchange = RefreshExchange {
                calls: Default::default(),
                response,
            };
            let result = query_usage_with(
                &state,
                &json!({"accountId":account.id}),
                &home,
                &exchange,
                |_| async { panic!("刷新失败后不应查询额度") },
            )
            .await;
            assert!(result.is_err());
            assert_eq!(exchange.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let saved = store.get(&account.id).unwrap().unwrap();
            assert_eq!(saved.auth, account.auth);
            assert_eq!(saved.summary(None)["invalid"], response == "invalid_grant");
            let mut next = saved;
            next.auth["tokens"]["access_token"] = json!("replacement");
            store.upsert(next).unwrap();
            assert!(!store.get(&account.id).unwrap().unwrap().invalid);
        }
    }

    #[async_trait::async_trait]
    impl oauth::TokenExchange for CallbackExchange {
        async fn exchange(&self, grant: Value) -> anyhow::Result<Value> {
            assert_eq!(grant["grant_type"], "authorization_code");
            assert_eq!(grant["redirect_uri"], "http://localhost:1455/auth/callback");
            assert!(!grant["code_verifier"].as_str().unwrap().is_empty());
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(json!({"access_token":"fake-access", "account_id":"pasted-account"}))
        }
    }

    #[tokio::test]
    async fn commands_official_account_oauth_paste_validates_and_consumes_once() {
        for prefix in ["http://localhost:1455/auth/callback?", "", "?"] {
            let (_dir, home, state, _) = fixture();
            let exchange = Arc::new(CallbackExchange(std::sync::atomic::AtomicUsize::new(0)));
            let held = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let session =
                oauth::start_login_on_port(exchange.clone(), held.local_addr().unwrap().port())
                    .await
                    .unwrap();
            assert!(!session.callback_listening);
            assert!(
                session
                    .callback_error
                    .as_deref()
                    .unwrap()
                    .contains("已被占用")
            );
            let auth = reqwest::Url::parse(&session.auth_url).unwrap();
            let expected = auth
                .query_pairs()
                .find(|(key, _)| key == "state")
                .unwrap()
                .1
                .into_owned();
            state
                .official_account_logins
                .lock()
                .await
                .insert("paste".into(), session);
            let before = state.official_accounts().payload(&home).unwrap();
            for (query, message) in [
                ("code=fake&state=wrong".to_string(), "状态校验失败"),
                (
                    format!("error=denied&error_description=用户拒绝&state={expected}"),
                    "用户拒绝",
                ),
                (format!("state={expected}"), "缺少授权码"),
            ] {
                let error = invoke(
                    &state,
                    "submit_official_account_login_callback",
                    &json!({"loginId":"paste", "callbackUrl":query}),
                    &home,
                )
                .await
                .unwrap_err();
                assert!(error.contains(message), "{error}");
                assert_eq!(exchange.0.load(std::sync::atomic::Ordering::SeqCst), 0);
                assert_eq!(state.official_accounts().payload(&home).unwrap(), before);
                assert_eq!(
                    poll_login(&state, "paste", &home).await.unwrap()["status"],
                    "wait"
                );
            }
            let args = json!({"loginId":"paste", "callbackUrl":format!("{prefix}code=fake&state={expected}")});
            let result = invoke(
                &state,
                "submit_official_account_login_callback",
                &args,
                &home,
            )
            .await
            .unwrap();
            assert_eq!(result["accounts"].as_array().unwrap().len(), 2);
            assert!(result["accountId"].is_string());
            let cancel_error = invoke(
                &state,
                "cancel_official_account_login",
                &json!({"loginId":"paste"}),
                &home,
            )
            .await
            .unwrap_err();
            assert!(cancel_error.contains("无法取消"), "{cancel_error}");
            assert_eq!(
                poll_login(&state, "paste", &home).await.unwrap()["status"],
                "expired"
            );
            let saved = state.official_accounts().payload(&home).unwrap();
            assert!(
                invoke(
                    &state,
                    "submit_official_account_login_callback",
                    &args,
                    &home
                )
                .await
                .is_err()
            );
            assert_eq!(exchange.0.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(state.official_accounts().payload(&home).unwrap(), saved);
        }
    }

    #[tokio::test]
    async fn commands_official_account_oauth_unknown_cancelled_reject_paste() {
        let (_dir, home, state, _) = fixture();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let exchange = Arc::new(CallbackExchange(std::sync::atomic::AtomicUsize::new(0)));
        let session = oauth::start_login_with_listener(exchange.clone(), Ok(listener));
        assert!(session.callback_listening);
        state
            .official_account_logins
            .lock()
            .await
            .insert("cancelled".into(), session);
        invoke(
            &state,
            "cancel_official_account_login",
            &json!({"loginId":"cancelled"}),
            &home,
        )
        .await
        .unwrap();
        let replacement = oauth::start_login_on_port(exchange, port).await.unwrap();
        assert!(
            replacement.callback_listening,
            "{:?}",
            replacement.callback_error
        );
        for id in ["unknown", "cancelled"] {
            assert!(
                submit_login_callback(&state, id, "code=fake", &home)
                    .await
                    .unwrap_err()
                    .contains("已过期或已取消")
            );
        }
    }

    #[tokio::test]
    async fn commands_official_account_oauth_listener_wins_before_paste_or_poll() {
        let (_dir, home, state, _) = fixture();
        let exchange = Arc::new(CallbackExchange(std::sync::atomic::AtomicUsize::new(0)));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let session = oauth::start_login_with_listener(exchange.clone(), Ok(listener));
        let auth = reqwest::Url::parse(&session.auth_url).unwrap();
        let expected = auth
            .query_pairs()
            .find(|(key, _)| key == "state")
            .unwrap()
            .1
            .into_owned();
        state
            .official_account_logins
            .lock()
            .await
            .insert("listener".into(), session);
        let query = format!("code=fake&state={expected}");
        finish_browser_callback(address, &query).await;
        let before = state.official_accounts().payload(&home).unwrap();
        assert!(
            submit_login_callback(&state, "listener", &query, &home)
                .await
                .is_err()
        );
        assert_eq!(state.official_accounts().payload(&home).unwrap(), before);
        let result = poll_login(&state, "listener", &home).await.unwrap();
        assert_eq!(result["accounts"].as_array().unwrap().len(), 2);
        let cancel_error = invoke(
            &state,
            "cancel_official_account_login",
            &json!({"loginId":"listener"}),
            &home,
        )
        .await
        .unwrap_err();
        assert!(cancel_error.contains("无法取消"), "{cancel_error}");
        assert_eq!(
            poll_login(&state, "listener", &home).await.unwrap()["status"],
            "expired"
        );
        assert!(
            submit_login_callback(&state, "listener", &query, &home)
                .await
                .is_err()
        );
        assert_eq!(exchange.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    async fn finish_browser_callback(address: std::net::SocketAddr, query: &str) {
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        socket
            .write_all(
                format!("GET /auth/callback?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        tokio::time::timeout(Duration::from_secs(2), socket.read_to_string(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(response.starts_with("HTTP/1.1 200"));
    }

    #[tokio::test]
    async fn official_accounts_cancel_prevents_browser_login_waiting_to_write() {
        assert_cancel_prevents_login_write(false).await;
    }

    #[tokio::test]
    async fn official_accounts_cancel_prevents_manual_login_waiting_to_write() {
        assert_cancel_prevents_login_write(true).await;
    }

    async fn assert_cancel_prevents_login_write(manual: bool) {
        let (_dir, home, state, _) = fixture();
        let auth_path = home.join("auth.json");
        let auth_before = std::fs::read(&auth_path).unwrap();
        let accounts_before = state.official_accounts().payload(&home).unwrap();
        let exchange = Arc::new(CallbackExchange(Default::default()));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let listener = if manual {
            Err(anyhow::anyhow!("test uses an injected callback"))
        } else {
            Ok(listener)
        };
        let session = oauth::start_login_with_listener(exchange.clone(), listener);
        let url = reqwest::Url::parse(&session.auth_url).unwrap();
        let callback_state = url.query_pairs().find(|(key, _)| key == "state").unwrap().1;
        let query = format!("code=fake&state={callback_state}");
        if !manual {
            finish_browser_callback(address, &query).await;
        }
        state
            .official_account_logins
            .lock()
            .await
            .insert("login".into(), session);
        let write_guard = state.official_account_lock.lock().await;
        let finish = async {
            if manual {
                submit_login_callback(&state, "login", &query, &home).await
            } else {
                poll_login(&state, "login", &home).await
            }
        };
        tokio::pin!(finish);
        assert!(futures_util::poll!(&mut finish).is_pending());
        assert_eq!(exchange.0.load(Ordering::SeqCst), 1);
        assert_eq!(
            invoke(
                &state,
                "cancel_official_account_login",
                &json!({"loginId":"login"}),
                &home
            )
            .await
            .unwrap()["status"],
            "ok"
        );
        drop(write_guard);
        let result = finish.await;
        assert_eq!(
            state.official_accounts().payload(&home).unwrap(),
            accounts_before,
            "manual={manual}, result={result:?}"
        );
        assert_eq!(std::fs::read(&auth_path).unwrap(), auth_before);
        if manual {
            assert!(result.unwrap_err().contains("已过期或已取消"));
        } else {
            assert_eq!(result.unwrap()["status"], "expired");
        }
    }

    fn fixture() -> (tempfile::TempDir, PathBuf, Arc<AppState>, String) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        std::fs::create_dir(&home).unwrap();
        let state = Arc::new(AppState::with_store(ConfigStore::new(
            dir.path().join("codey/config.json"),
        )));
        let account = state.official_accounts().upsert(Account::from_auth(json!({"auth_mode":"chatgpt",
            "tokens":{"account_id":"test-account","access_token":"secret-access","refresh_token":"secret-refresh"}})).unwrap()).unwrap();
        std::fs::write(
            home.join("auth.json"),
            serde_json::to_vec_pretty(&account.auth).unwrap(),
        )
        .unwrap();
        (dir, home, state, account.id)
    }

    #[tokio::test]
    async fn subscription_rejects_invalid_account_before_creating_client() {
        let (_dir, home, state, id) = fixture();
        let store = state.official_accounts();
        let mut account = store.get(&id).unwrap().unwrap();
        account.invalid = true;
        let saved = store.save_credentials(account).unwrap();
        let error = invoke(
            &state,
            "query_official_account_subscription",
            &json!({"accountId":id}),
            &home,
        )
        .await
        .unwrap_err();
        assert_eq!(error, "官方账号已失效，请重新添加账号");
        assert!(state.http_client.get().is_none());
        let after = store.get(&id).unwrap().unwrap();
        assert!(after.invalid);
        assert_eq!(after.generation, saved.generation);
    }

    #[tokio::test]
    async fn commands_official_accounts_import_list_switch_remove_never_start_runtime() {
        let (_dir, home, state, id) = fixture();
        let config_toml = b"profile = 'work'\n[profiles.work]\nmodel_provider = 'relay'\n[model_providers.relay]\nbase_url = 'https://relay.example/v1'\n";
        std::fs::write(home.join("config.toml"), config_toml).unwrap();
        state.config.write().await.default_model = "global-model".into();
        let original = std::fs::read(home.join("auth.json")).unwrap();
        let modified = std::fs::metadata(home.join("auth.json"))
            .unwrap()
            .modified()
            .unwrap();
        state.sync_official_accounts_at_startup(&home).unwrap();
        for command in ["list_official_accounts", "import_current_codex_login"] {
            let payload = invoke(&state, command, &json!({}), &home).await.unwrap();
            assert_eq!(payload["defaultAccountId"], id);
            assert!(!payload.to_string().contains("secret-"));
            assert!(!payload.to_string().contains("tokens"));
        }
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), original);
        assert_eq!(
            std::fs::metadata(home.join("auth.json"))
                .unwrap()
                .modified()
                .unwrap(),
            modified
        );
        let switched = invoke(
            &state,
            "set_default_official_account",
            &json!({"accountId":id}),
            &home,
        )
        .await
        .unwrap();
        assert_eq!(switched["restartRequired"], true);
        assert_eq!(
            state.config.read().await.selected_channel_id,
            Some(format!("official:{id}"))
        );
        assert_eq!(
            state
                .store
                .load()
                .unwrap()
                .selected_channel_config_provider_id
                .as_deref(),
            Some("relay")
        );
        assert_eq!(
            std::fs::read(home.join("config.toml")).unwrap(),
            config_toml
        );
        assert!(state.runtime.lock().await.is_none());
        let before_remove = std::fs::read(home.join("auth.json")).unwrap();
        let removed = invoke(
            &state,
            "remove_official_account",
            &json!({"accountId":id}),
            &home,
        )
        .await
        .unwrap();
        assert_eq!(removed["accounts"], json!([]));
        assert_eq!(
            std::fs::read(home.join("auth.json")).unwrap(),
            before_remove
        );
    }

    #[tokio::test]
    async fn commands_official_accounts_switch_resolves_fallback_without_persisting_it() {
        for step in 0..3 {
            let (_dir, home, state, id) = fixture();
            let channel_id = format!("official:{id}");
            std::fs::write(home.join("config.toml"), "model='codex-model'\n").unwrap();
            {
                let mut config = state.config.write().await;
                if step == 0 {
                    config
                        .default_models_by_channel
                        .insert(channel_id.clone(), "channel-model".into());
                }
                if step <= 1 {
                    config.default_model = "global-model".into();
                }
            }
            let before = state.config.read().await.default_models_by_channel.clone();
            switch_account(&state, &id, &home).await.unwrap();
            let config = state.config.read().await.clone();
            let overrides = crate::channels::runtime_overrides(&home, &config)
                .unwrap()
                .join("\n")
                .parse::<toml_edit::DocumentMut>()
                .unwrap();
            assert_eq!(
                overrides["model"].as_str(),
                Some(["channel-model", "global-model", "codex-model"][step])
            );
            assert_eq!(config.default_models_by_channel, before);
            assert_eq!(
                state.store.load().unwrap().default_models_by_channel,
                before
            );
        }
    }

    #[tokio::test]
    async fn commands_official_accounts_switch_without_any_default_model_fails_before_touching_auth()
     {
        let (_dir, home, state, _id) = fixture();
        let second = state
            .official_accounts()
            .upsert(
                Account::from_auth(json!({"auth_mode":"chatgpt",
            "tokens":{"account_id":"second-account","access_token":"second-secret"}}))
                .unwrap(),
            )
            .unwrap();
        let original = std::fs::read(home.join("auth.json")).unwrap();
        let before = state.config.read().await.clone();
        assert!(before.default_model.is_empty());
        let error = invoke(
            &state,
            "set_default_official_account",
            &json!({"accountId":second.id}),
            &home,
        )
        .await
        .unwrap_err();
        assert!(error.contains("请先设置默认模型"), "{error}");
        assert_eq!(std::fs::read(home.join("auth.json")).unwrap(), original);
        let after = state.config.read().await.clone();
        assert_eq!(after.settings_revision, before.settings_revision);
        assert_eq!(after.selected_channel_id, before.selected_channel_id);
        assert_eq!(
            state.store.load().unwrap().settings_revision,
            before.settings_revision
        );

        // 渠道默认模型优先于全局默认模型。
        let channel_id = format!("official:{}", second.id);
        state.config.write().await.default_model = "global-model".into();
        state
            .config
            .write()
            .await
            .default_models_by_channel
            .insert(channel_id.clone(), "channel-model".into());
        invoke(
            &state,
            "set_default_official_account",
            &json!({"accountId":second.id}),
            &home,
        )
        .await
        .unwrap();
        assert_ne!(std::fs::read(home.join("auth.json")).unwrap(), original);
        assert_eq!(
            state.config.read().await.default_models_by_channel[&channel_id],
            "channel-model"
        );
    }

    #[tokio::test]
    async fn commands_official_accounts_quota_uses_requested_credentials_and_rejects_stale_display()
    {
        let (_dir, home, state, id) = fixture();
        let second = state
            .official_accounts()
            .upsert(
                Account::from_auth(json!({"auth_mode":"chatgpt",
            "tokens":{"account_id":"second-account","access_token":"second-secret"}}))
                .unwrap(),
            )
            .unwrap();
        let args = json!({"accountId":second.id,"forceRefresh":true});
        let response = query_usage_with(
            &state,
            &args,
            &home,
            &CallbackExchange(Default::default()),
            |auth| async move {
                assert_eq!(auth.access_token, "second-secret");
                assert_eq!(auth.account_id.as_deref(), Some("second-account"));
                Ok(account_usage::AccountUsageSnapshot {
                    plan_type: Some("plus".into()),
                    primary: None,
                    secondary: None,
                    credits: None,
                    reset_credits: Some(account_usage::AccountResetCredits {
                        available_count: 2,
                        next_expires_at: Some(1_800_000_000),
                        expires_at: vec![1_800_000_000, 1_800_600_000],
                    }),
                    additional_limits: vec![],
                    account_label: None,
                    fetched_at: 10,
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(response["status"], "ok");
        assert_eq!(
            response["resetCredits"],
            json!({
                "availableCount": 2,
                "nextExpiresAt": 1_800_000_000,
                "expiresAt": [1_800_000_000, 1_800_600_000]
            })
        );
        assert!(!response.to_string().contains("secret"));
        assert_eq!(
            state
                .official_accounts()
                .get(&second.id)
                .unwrap()
                .unwrap()
                .plan_type
                .as_deref(),
            Some("plus")
        );
        let generation = response["authGeneration"].as_u64().unwrap();
        let args = json!({"accountId":second.id,"authGeneration":generation,"snapshot":response});
        assert_eq!(
            invoke(&state, "store_official_account_usage", &args, &home)
                .await
                .unwrap()["status"],
            "ok"
        );
        let wrong_account = json!({"accountId":id,"authGeneration":generation,"snapshot":response});
        assert!(
            invoke(
                &state,
                "store_official_account_usage",
                &wrong_account,
                &home
            )
            .await
            .is_err()
        );
        let mut changed = second;
        changed.auth["tokens"]["access_token"] = json!("new-secret");
        state.official_accounts().upsert(changed).unwrap();
        assert!(
            invoke(&state, "store_official_account_usage", &args, &home)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn commands_official_accounts_cancel_and_expired_poll_are_token_free() {
        let (_dir, home, state, _) = fixture();
        let args = json!({"loginId":"missing"});
        assert_eq!(
            invoke(&state, "cancel_official_account_login", &args, &home)
                .await
                .unwrap(),
            json!({"status":"ok"})
        );
        assert_eq!(
            invoke(&state, "poll_official_account_login", &args, &home)
                .await
                .unwrap()["status"],
            "expired"
        );
    }
}
