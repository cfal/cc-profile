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
