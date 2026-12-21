// Synthetic responses. Never read a real credential or create a network client.
use async_trait::async_trait;
use ccp_providers::*;
use serde_json::{Value, json};
use std::{
    collections::{HashSet, VecDeque},
    sync::Mutex,
};
use time::OffsetDateTime;

struct Fixture<'a>(Mutex<VecDeque<(&'a str, Result<Value>)>>);

#[async_trait]
impl Http for Fixture<'_> {
    async fn get(&self, url: &str) -> Result<Value> {
        let (expected, response) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        assert_eq!(url, expected);
        response
    }
}

async fn run(
    id: &str,
    fields: &[(&str, &str)],
    requests: Vec<(&str, Result<Value>)>,
) -> Result<Value> {
    let provider = lookup(id).unwrap();
    let mut config = Config::from([("api_key".into(), "fixture-key".into())]);
    for (key, value) in fields {
        config.insert(key.to_string(), value.to_string());
    }
    provider.validate(&config)?;
    let http = Fixture(Mutex::new(requests.into()));
    let result = provider
        .fetch(&FetchContext {
            http: &http,
            config: &config,
            now: OffsetDateTime::from_unix_timestamp(1735689600).unwrap(),
        })
        .await;
    assert!(http.0.lock().unwrap().is_empty());
    let snapshot = result?;
    snapshot.validate()?;
    Ok(serde_json::to_value(snapshot).unwrap())
}

#[test]
fn descriptors_have_distinct_ids_and_reject_unknown_fields() {
    let mut ids = HashSet::new();
    for provider in PROVIDERS {
        let d = provider.descriptor();
        assert!(ids.insert(d.id));
        assert!(provider.validate(&Config::new()).is_err());
        assert!(
            provider
                .validate(&Config::from([
                    ("api_key".into(), "fixture".into()),
                    ("other".into(), "x".into())
                ]))
                .is_err()
        );
        assert!(
            d.fields
                .iter()
                .any(|f| f.key == "api_key" && matches!(f.kind, FieldType::Secret))
        );
    }
}

#[tokio::test]
async fn moonshot_currency_is_bound_to_the_selected_origin() {
    for (region, currency, endpoint) in [
        ("cn", "CNY", "https://api.moonshot.cn/v1/users/me/balance"),
        (
            "global",
            "USD",
            "https://api.moonshot.ai/v1/users/me/balance",
        ),
    ] {
        let mut data = json!({"status":true, "code":0,"data":{"available_balance":0,"cash_balance":-0.125,"voucher_balance":0.125}});
        let m = run(
            "moonshot",
            &[("region", region)],
            vec![(endpoint, Ok(data.clone()))],
        )
        .await
        .unwrap();
        assert_eq!(
            m["items"][0]["value"],
            json!({"type":"money","amount":"0","currency":currency})
        );
        assert_eq!(m["items"][1]["value"]["amount"], "-0.125");
        data["data"]["available_balance"] = Value::Null;
        assert!(
            run(
                "moonshot",
                &[("region", region)],
                vec![(endpoint, Ok(data))]
            )
            .await
            .is_err()
        );
    }
    assert!(
        run("moonshot", &[("region", "unknown")], vec![])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn moonshot_china_keeps_the_available_balance_without_optional_details() {
    let url = "https://api.moonshot.cn/v1/users/me/balance";
    let region = &[("region", "cn")];
    let body = json!({"code": "0", "status": true, "data":{"available_balance":"49.58894"}});
    let snapshot = run("moonshot", region, vec![(url, Ok(body))])
        .await
        .unwrap();
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
    assert_eq!(
        snapshot["items"][0]["value"],
        json!({"type":"money", "amount":"49.58894", "currency":"CNY"})
    );
    let err = run(
        "moonshot",
        region,
        vec![(url, Err(ProviderError::Unauthorized))],
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("Kimi Code"));
}

const KIMI: &str = "https://api.kimi.com/coding/v1/usages";

#[tokio::test]
async fn kimi_china_prefers_counters_and_separates_extra_usage_from_plan_limits() {
    let data = json!({
        "usage":{"limit":"100","used":"85","remaining":"15","resetTime":"2025-01-02T08:00:00+08:00"},
        "limits":[
            {"window":{"duration":1,"timeUnit":"TIME_UNIT_DAY"},"detail":{"limit":1,"used":1}},
            {"window":{"duration":"300","timeUnit":"TIME_UNIT_MINUTE"},
             "detail":{"limit":100,"remaining":"92","resetAt":"1735707600"}}
        ],
        "usages":{"limit_7d":{"used_ratio":0},"limit_5h":{"used_ratio":0}},
        "boosterWallet":{
            "enabled":true, "balance":{"type":"BOOSTER","amountLeft":"320000000"},
            "monthlyChargeLimitEnabled":true,
            "monthlyUsed":{"priceInCents":"125","currency":"CNY"},
            "monthlyChargeLimit":{"priceInCents":1234,"currency":"CNY"}
        }
    });
    let snapshot = run("kimi", &[], vec![(KIMI, Ok(data))]).await.unwrap();
    let items = snapshot["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["label"], "5-hour");
    assert_eq!(items[0]["value"]["used"], "8");
    assert_eq!(items[0]["presentation"]["direction"], "remaining");
    assert_eq!(items[0]["reset_at_ms"], 1735707600000_i64);
    assert_eq!(items[1]["label"], "Weekly");
    assert_eq!(items[1]["value"]["used"], "85");
    assert_eq!(items[1]["reset_at_ms"], 1735776000000_i64);
    assert_eq!(items[2]["value"]["text"], "Enabled");
    assert_eq!(items[3]["value"]["amount"], "3.20");
    assert_eq!(
        items[4]["value"],
        json!({"type":"budget","spent":"1.25","limit":"12.34","currency":"CNY"})
    );
}

#[tokio::test]
async fn kimi_handles_ratio_only_plans_and_no_weekly_limit() {
    let data = json!({
        "usage":{"limit":0,"remaining":0},
        "usages":{
            "limit_5h":{"used_ratio":"0.625","reset_time":1735707600000_i64},
            "limit_month_total":{"used_ratio":0.5,"reset_time":"bad"},
            "limit_month_code":{"used_ratio":0.25}
        },
        "boosterWallet":{"monthlyUsed":0,"monthlyChargeLimit":"500","monthlyChargeLimitEnabled":false}
    });
    let snapshot = run("kimi", &[], vec![(KIMI, Ok(data))]).await.unwrap();
    let items = snapshot["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["value"]["used_pct"], 62.5);
    assert_eq!(items[0]["reset_at_ms"], 1735707600000_i64);
    assert_eq!(items[1]["id"], "month_total");
    assert_eq!(items[1]["value"]["used_pct"], 50.0);
    assert!(items[1]["reset_at_ms"].is_null());
    assert_eq!(items[2]["id"], "month_code");
    assert_eq!(items[2]["value"]["used_pct"], 25.0);
    assert_eq!(
        items[3]["value"],
        json!({"type":"money","amount":"0","currency":"CNY"})
    );
}

#[tokio::test]
async fn kimi_rejects_invalid_readings_and_never_retries_on_a_billing_host() {
    for data in [
        json!({}),
        json!({"usage":{"limit":0,"used":1}}),
        json!({"usage":{"limit":100}}),
        json!({"usages":{"limit_5h":{"used_ratio":2}}}),
    ] {
        assert_eq!(
            run("kimi", &[], vec![(KIMI, Ok(data))]).await.unwrap_err(),
            ProviderError::InvalidResponse
        );
    }
    let err = run("kimi", &[], vec![(KIMI, Err(ProviderError::Unauthorized))])
        .await
        .unwrap_err();
    assert!(err.message().contains("Moonshot AI"));
    let data = json!({"usage":{"limit":100,"remaining":110,"reset_at":1735707600}});
    let snapshot = run("kimi", &[], vec![(KIMI, Ok(data))]).await.unwrap();
    assert_eq!(snapshot["items"][0]["value"]["used"], "0");
    assert_eq!(snapshot["items"][0]["reset_at_ms"], 1735707600000_i64);
}

const ZAI: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
const BIGMODEL: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit";
const BALANCE: &str = "https://www.bigmodel.cn/api/biz/account/query-customer-account-report";

fn glm_limits() -> Result<Value> {
    Ok(
        json!({"success":true,"code":200,"data":{"planName":"Pro","limits":[
            {"type":"TOKENS_LIMIT","unit":3,"number":5,"percentage":0,"nextResetTime":1735800000000i64},
            {"type":"CREDIT_LIMIT","unit":6,"number":1,"usage":1000,"currentValue":10,"remaining":760,"percentage":1,"nextResetTime":1735800000000i64},
            {"type":"TIME_LIMIT","unit":5,"number":1,"percentage":80},
            {"type":"NEW_LIMIT"}
        ]}}),
    )
}

#[tokio::test]
async fn glm_quota_keeps_precise_counts_and_only_plausible_resets() {
    let r = run("zai", &[], vec![(ZAI, glm_limits())]).await.unwrap();
    assert_eq!(r["plan"], "Pro");
    assert_eq!(r["items"].as_array().unwrap().len(), 3);
    assert_eq!(r["items"][0]["value"]["used_pct"], 0.0);
    assert_eq!(r["items"][0]["reset_at_ms"], Value::Null);
    assert_eq!(r["items"][1]["value"]["used"], "240");
    assert_eq!(r["items"][1]["reset_at_ms"], 1735800000000i64);
    assert_eq!(r["items"][2]["presentation"]["direction"], "remaining");
    assert_eq!(r["warnings"].as_array().unwrap().len(), 1);
    let empty = json!({"success":true,"code":200,"data":{"limits":[]}});
    assert!(run("zai", &[], vec![(ZAI, Ok(empty))]).await.is_err());
}

#[tokio::test]
async fn bigmodel_supports_prepaid_only_and_independent_balance_failures() {
    let prepaid = Ok(json!({"success":false,"code":500,"msg":"当前用户不存在coding plan"}));
    let money = Ok(json!({"success":true,"data":{"availableBalance":null,"balance":"23.48"}}));
    let r = run("bigmodel", &[], vec![(BIGMODEL, prepaid), (BALANCE, money)])
        .await
        .unwrap();
    assert_eq!(r["items"][0]["value"]["amount"], "23.48");
    assert_eq!(r["items"][0]["value"]["currency"], "CNY");
    let r = run(
        "bigmodel",
        &[],
        vec![
            (BIGMODEL, glm_limits()),
            (BALANCE, Err(ProviderError::Network)),
        ],
    )
    .await
    .unwrap();
    assert_eq!(r["items"].as_array().unwrap().len(), 3);
    assert_eq!(r["warnings"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn together_follows_encoded_cursor_and_distinguishes_prepaid_spend() {
    let first =
        "https://api.together.ai/v1/org/billing/usage?month=2025-01&granularity=hour&limit=100";
    let second = format!("{first}&after=a%2Fb%3D");
    let a = json!({"billing_period":"2025-01","currency":"USD","data":[{"line_items":[{"cost":"0.1","applied_credit":{"type":"PREPAID"}}]}],"next_cursor":"a/b="});
    let b = json!({"billing_period":"2025-01","currency":"USD","data":[{"line_items":[{"cost":"0.2"}]}],"next_cursor":null});
    let r = run(
        "together",
        &[],
        vec![(first, Ok(a.clone())), (&second, Ok(b))],
    )
    .await
    .unwrap();
    assert_eq!(r["items"][0]["value"]["amount"], "0.3");
    assert_eq!(r["items"][1]["value"]["amount"], "0.1");
    assert_eq!(
        run(
            "together",
            &[],
            vec![(first, Ok(a.clone())), (&second, Ok(a))]
        )
        .await,
        Err(ProviderError::InvalidResponse)
    );
}

#[tokio::test]
async fn fireworks_discovers_one_account_and_sums_rated_costs_by_currency() {
    let accounts = "https://api.fireworks.ai/v1/accounts";
    let summary = "https://api.fireworks.ai/v1/accounts/my-slug/billing/summary?startTime=2024-12-02T00%3A00%3A00Z&endTime=2025-01-01T00%3A00%3A00Z";
    let r = run(
        "fireworks",
        &[],
        vec![
            (
                accounts,
                Ok(json!({"accounts":[{"name":"accounts/my-slug"}]})),
            ),
            (
                summary,
                Ok(json!({"lineItems":[
                    {"totalCost":{"units":"2","nanos":125000000,"currencyCode":"USD"}},
                    {"totalCost":{"units":"1","currencyCode":"USD"}},
                    {"totalCost":{"units":"4","currencyCode":"CNY"}}
                ]})),
            ),
        ],
    )
    .await
    .unwrap();
    assert_eq!(r["items"][0]["value"]["currency"], "CNY");
    assert_eq!(r["items"][1]["value"]["amount"], "3.125000000");
    assert!(
        run(
            "fireworks",
            &[("account_slug", "my-slug")],
            vec![(summary, Ok(json!({"lineItems":[]})))]
        )
        .await
        .is_err()
    );
    let ambiguous = run(
        "fireworks",
        &[],
        vec![
            (
                accounts,
                Ok(json!({"accounts":[{"id":"one"}],"nextPageToken":"two?"})),
            ),
            (
                "https://api.fireworks.ai/v1/accounts?pageToken=two%3F",
                Ok(json!({"accounts":[{"id":"two"}]})),
            ),
        ],
    )
    .await;
    assert!(matches!(ambiguous, Err(ProviderError::Account(_))));
    assert!(
        run("fireworks", &[("account_slug", "../other")], vec![])
            .await
            .is_err()
    );
}
