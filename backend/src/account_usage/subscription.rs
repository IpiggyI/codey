use anyhow::{Context, Result, bail};
use reqwest::RequestBuilder;
use serde_json::Value;

use super::{
    MAX_ACCOUNT_USAGE_RESPONSE_BYTES, OfficialAuth, official_account_request, unix_timestamp,
};
use crate::system_proxy_client::SystemProxyClient;

const CHATGPT_API: &str = "https://chatgpt.com/backend-api";

pub(crate) async fn query_subscription_expiry(
    client: &SystemProxyClient,
    auth: &OfficialAuth,
) -> Result<Option<u64>> {
    fetch_expiry(client, CHATGPT_API, auth).await
}

async fn request_json(request: RequestBuilder, auth: &OfficialAuth) -> Result<Value> {
    let response = official_account_request(request, auth)
        .header("Origin", "https://chatgpt.com")
        .header("Referer", "https://chatgpt.com/")
        .send()
        .await
        .context("请求官方订阅信息失败")?;
    if !response.status().is_success() {
        bail!("官方订阅接口返回 {}", response.status());
    }
    let body = crate::http_response::read_bounded_body(
        response,
        MAX_ACCOUNT_USAGE_RESPONSE_BYTES,
        "官方订阅响应",
    )
    .await?;
    serde_json::from_slice(&body).context("官方订阅响应格式无效")
}

async fn fetch_expiry(
    client: &SystemProxyClient,
    base: &str,
    auth: &OfficialAuth,
) -> Result<Option<u64>> {
    let id = auth.account_id.as_deref().context("缺少官方账号标识")?;
    let url = format!("{base}/accounts/check/v4-2023-04-27");
    let check = request_json(client.current(&url).await.get(&url), auth).await;
    if let Ok(payload) = &check
        && let Some(entry) = matching_account(payload, id)
        && let Ok(Some(expires_at)) = future_expiry(&entry["entitlement"]["expires_at"])
    {
        return Ok(Some(expires_at));
    }

    // 部分 Plus 账号只有订阅接口提供本期截止时间。工作区不匹配时也只查原账号。
    if id == "default" {
        return check.map(|_| None);
    }
    let url = format!("{base}/subscriptions");
    let request = client
        .current(&url)
        .await
        .get(&url)
        .query(&[("account_id", id)]);
    let subscription = request_json(request, auth).await?;
    match &subscription["active_until"] {
        Value::Null => Ok(None),
        Value::String(value) if value.trim().is_empty() => Ok(None),
        value => future_expiry(value),
    }
}

fn future_expiry(value: &Value) -> Result<Option<u64>> {
    let invalid = "官方返回的套餐到期时间格式无效";
    let text = value
        .as_str()
        .map(str::trim)
        .filter(|text| text.is_ascii())
        .context(invalid)?;
    let time = crate::chrono::DateTime::parse_from_rfc3339(text).context(invalid)?;
    Ok(u64::try_from(time.timestamp())
        .ok()
        .filter(|time| *time > unix_timestamp()))
}

fn matching_account<'a>(payload: &'a Value, expected: &str) -> Option<&'a Value> {
    payload["accounts"]
        .as_object()?
        .iter()
        .find_map(|(key, entry)| {
            let account = &entry["account"];
            // 映射键可能是 default，优先使用记录里的实际账号 ID。
            let id = account["account_id"]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .unwrap_or(key);
            (id.eq_ignore_ascii_case(expected) && !deactivated(entry) && !deactivated(account))
                .then_some(entry)
        })
}

fn deactivated(value: &Value) -> bool {
    ["deactivated", "is_deactivated", "disabled", "is_disabled"]
        .iter()
        .any(|key| value[*key] == true)
        || ["deactivated_at", "disabled_at", "deleted_at"]
            .iter()
            .any(|key| {
                value[*key]
                    .as_str()
                    .is_some_and(|date| !date.trim().is_empty())
            })
        || ["status", "state"].iter().any(|key| {
            value[*key].as_str().is_some_and(|status| {
                matches!(
                    status.trim().to_ascii_lowercase().as_str(),
                    "deactivated" | "disabled" | "deleted" | "inactive" | "suspended"
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn account_selection_respects_the_actual_id_and_ignores_disabled_workspaces() {
        let payload = json!({"accounts": {
            "personal": { "account": {"account_id": "workspace", "is_default": true} },
            "default": { "account": {"account_id": "PERSONAL"} },
            "removed": { "account": {"is_deactivated": true} },
            "closed": { "state": "disabled" },
            "team": { "account": {"plan_type": "team"} }
        }});
        assert_eq!(
            matching_account(&payload, "personal"),
            Some(&payload["accounts"]["default"])
        );
        assert_eq!(
            matching_account(&payload, "team"),
            Some(&payload["accounts"]["team"])
        );
        for id in ["removed", "closed", "unknown"] {
            assert!(matching_account(&payload, id).is_none());
        }
    }

    // 仅监听本机，依次核对请求路径和凭据，缺少预期请求或多发一次都会失败。
    async fn lookup(responses: Vec<(&str, u16, Value)>) -> Result<Option<u64>> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/backend-api", listener.local_addr().unwrap());
        let client =
            SystemProxyClient::new_blocking(|| reqwest::Client::builder().no_proxy()).unwrap();
        let auth = OfficialAuth {
            access_token: "test-token".into(),
            account_id: Some("acct+a".into()),
            account_label: None,
        };
        let server = async {
            for (path, status, body) in responses {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
                }
                assert!(headers.starts_with(&format!("GET /backend-api/{path} HTTP/1.1\r\n")));
                assert!(headers.contains("authorization: Bearer test-token\r\n"));
                assert_eq!(
                    headers
                        .lines()
                        .filter(|line| line.starts_with("user-agent:"))
                        .collect::<Vec<_>>(),
                    ["user-agent: codex_cli_rs"]
                );
                assert!(headers.contains("chatgpt-account-id: acct+a\r\n"));
                assert!(headers.contains("origin: https://chatgpt.com\r\n"));
                assert!(headers.contains("referer: https://chatgpt.com/\r\n"));
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            drop(listener);
        };
        let (_, result) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, fetch_expiry(&client, &base, &auth))
        })
        .await
        .unwrap();
        result
    }

    const CHECK: &str = "accounts/check/v4-2023-04-27";
    const SUBSCRIPTION: &str = "subscriptions?account_id=acct%2Ba";

    #[tokio::test]
    async fn matching_entitlement_uses_the_local_offset_without_a_second_request() {
        let payload = json!({"accounts": {
            "default": {
                "account": {"account_id": "acct+a"},
                "entitlement": {"expires_at": "2099-12-31T23:59:00+08:00"}
            }
        }});
        assert_eq!(
            lookup(vec![(CHECK, 200, payload)]).await.unwrap(),
            Some(4_102_415_940)
        );
    }

    #[tokio::test]
    async fn missing_expired_or_unrelated_entitlements_use_the_target_subscription() {
        for (status, payload) in [
            (
                200,
                json!({"accounts": {"acct+a": {"account": {"plan_type": "plus"}}}}),
            ),
            (
                200,
                json!({"accounts": {"acct+a": {"entitlement": {"expires_at": "2000-01-01T00:00:00Z"}}}}),
            ),
            (
                200,
                json!({"accounts": {"workspace": {
                    "account": {"is_default": true},
                    "entitlement": {"expires_at": "2099-01-01T00:00:00Z"}
                }}}),
            ),
            (403, json!({})),
        ] {
            let result = lookup(vec![
                (CHECK, status, payload),
                (
                    SUBSCRIPTION,
                    200,
                    json!({"active_until": "2099-12-31T15:59:00.000Z", "will_renew": true}),
                ),
            ])
            .await
            .unwrap();
            assert_eq!(result, Some(4_102_415_940));
        }
    }

    #[tokio::test]
    async fn expired_subscription_does_not_supply_an_expiry() {
        let result = lookup(vec![
            (CHECK, 200, json!({"accounts": {}})),
            (
                SUBSCRIPTION,
                200,
                json!({"active_until": "2000-01-01T08:00:00+08:00"}),
            ),
        ])
        .await
        .unwrap();
        assert_eq!(result, None);
    }

    #[tokio::test]
    async fn subscription_never_uses_token_expiry_or_exposes_error_bodies() {
        let lookup_result = |status, body| {
            lookup(vec![
                (CHECK, 200, json!({"accounts": {}})),
                (SUBSCRIPTION, status, body),
            ])
        };
        assert_eq!(
            lookup_result(
                200,
                json!({"exp": 4_102_415_940_u64, "expires_at": "2099-12-31T00:00:00Z"})
            )
            .await
            .unwrap(),
            None
        );
        assert!(
            lookup_result(200, json!({"active_until": "invalid"}))
                .await
                .is_err()
        );
        let error = lookup_result(401, json!({"error": "sensitive"}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("401"));
        assert!(!error.to_string().contains("sensitive"));
    }
}
