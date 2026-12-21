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
    run_at(id, fields, requests, 1735689600).await
}

async fn run_at(
    id: &str,
    fields: &[(&str, &str)],
    requests: Vec<(&str, Result<Value>)>,
    timestamp: i64,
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
            now: OffsetDateTime::from_unix_timestamp(timestamp).unwrap(),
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
const BALANCE: &str = "https://open.bigmodel.cn/api/biz/account/query-customer-account-report";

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
async fn bigmodel_lists_plan_limits_before_the_available_balance() {
    let money =
        json!({"success":true,"code":200,"data":{"availableBalance":12.34,"balance":15.00}});
    let r = run(
        "bigmodel",
        &[],
        vec![(BIGMODEL, glm_limits()), (BALANCE, Ok(money))],
    )
    .await
    .unwrap();
    assert_eq!(r["plan"], "Pro");
    let items = r["items"].as_array().unwrap();
    assert_eq!(items[0]["label"], "5-hour · Tokens");
    assert_eq!(items[1]["label"], "Weekly · Credits");
    assert_eq!(items.len(), 4);
    let balance = items.last().unwrap();
    assert_eq!(balance["value"]["amount"], "12.34");
    assert_eq!(balance["value"]["currency"], "CNY");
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
    assert!(
        r["warnings"][1]
            .as_str()
            .unwrap()
            .contains("network or proxy")
    );
}

#[tokio::test]
async fn together_explains_key_scope_when_billing_access_is_denied() {
    let url =
        "https://api.together.ai/v1/org/billing/usage?month=2025-01&granularity=hour&limit=100";
    let denied = run(
        "together",
        &[],
        vec![(url, Err(ProviderError::Unauthorized))],
    )
    .await
    .unwrap_err();
    assert!(denied.message().contains("organization API key"));
    assert!(denied.message().contains("Project keys"));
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
    let summary = "https://api.fireworks.ai/v1/accounts/my-slug/billing/summary?startTime=2024-12-02T00%3A00%3A00Z&endTime=2025-01-02T00%3A00%3A00Z&granularity=DAILY";
    for (url, fields) in [
        (accounts, vec![]),
        (summary, vec![("account_slug", "my-slug")]),
    ] {
        let blocked = run(
            "fireworks",
            &fields,
            vec![(url, Err(ProviderError::PreconditionFailed))],
        )
        .await
        .unwrap_err();
        assert!(blocked.message().contains("spending limit"));
        assert!(blocked.message().contains("unpaid invoice"));
        assert!(!blocked.message().contains("my-slug"));
    }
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

const DEEP_BALANCE: &str = "https://api.deepinfra.com/payment/checklist?compute_owed=true";
const NEW_YEAR_MONTH: &str =
    "https://api.deepinfra.com/payment/usage?from=1735689600&to=1735732800";
const NEW_YEAR_WEEK: &str = "https://api.deepinfra.com/payment/usage?from=1735516800&to=1735732800";

fn interval(from: i64, to: i64) -> Value {
    json!({"fr":from * 1000,"to":to * 1000})
}

#[tokio::test]
async fn deepinfra_accepts_one_interval_across_months_and_uses_utc_boundaries() {
    // Monday, Dec 21. A UTC month request can carry the previous billing month label.
    let now = 1797859014;
    let month = json!({"period":"2026.11","interval":interval(1796083200,now),"total_cost":123});
    let today = json!({"period":"2026.12","interval":interval(1797811200,now),"total_cost":20});
    let rolling = json!({"period":"2026.11","interval":interval(1795305600,now),"total_cost":456,
        "items":[{"pricing_type":"tokens","units":2200000000_u64}]});
    let snapshot = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(json!({"stripe_balance":-10,"recent":0}))),
            (
                "https://api.deepinfra.com/payment/usage?from=1796083200&to=1797859014",
                Ok(json!({"months":[month]})),
            ),
            (
                "https://api.deepinfra.com/payment/usage?from=1797811200&to=1797859014",
                Ok(json!({"months":[today]})),
            ),
            (
                "https://api.deepinfra.com/payment/usage?from=1795305600&to=1797859014",
                Ok(json!({"months":[rolling]})),
            ),
        ],
        now,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["warnings"], json!([]));
    let rows = &snapshot["items"][1]["value"]["rows"];
    assert_eq!(rows[0]["spend"], "0.20");
    assert_eq!(rows[1]["spend"], "0.20");
    assert_eq!(rows[2]["spend"], "1.23");
    assert_eq!(rows[3]["spend"], "4.56");
    assert_eq!(rows[3]["tokens"], 2200000000_u64);
}

#[tokio::test]
async fn deepinfra_splits_a_week_across_years_and_counts_only_billed_tokens() {
    let checklist = json!({"stripe_balance":-20, "recent":3.25, "limit":100,
        "scoped_credits":[{"remaining_cents":6000}], "billing_email":"private@example.com"});
    let january = json!({"period":"2025.01","interval":interval(1735689600,1735732800),"total_cost":123,"items":[
        {"pricing_type":"input_tokens","units":1200}, {"pricing_type":"output_tokens","units":45},
        {"pricing_type":"time","units":2400},{"pricing_type":"discount","units":-3}
    ]});
    let december = json!({"period":"2024.12","interval":interval(1735516800,1735689600),
        "total_cost":85,"items":[{"pricing_type":"tokens","units":100}]});
    let prior = json!({"period":"2024.12","interval":interval(1733184000,1735689600),
        "total_cost":975,"items":[{"pricing_type":"tokens","units":2200000000_u64}]});
    let snapshot = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(checklist)),
            (NEW_YEAR_MONTH, Ok(json!({"months":[january]}))),
            (NEW_YEAR_WEEK, Ok(json!({"months":[january,december]}))),
            (
                "https://api.deepinfra.com/payment/usage?from=1733184000&to=1735732800",
                Ok(json!({"months":[prior,january]})),
            ),
        ],
        1735732800,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["warnings"], json!([]));
    assert!(!snapshot.to_string().contains("private"));
    let items = &snapshot["items"];
    assert_eq!(
        items[0]["value"],
        json!({"type":"money","amount":"16.75","currency":"USD"})
    );
    assert_eq!(items[1]["presentation"]["kind"], "table");
    assert_eq!(
        items[1]["value"]["rows"],
        json!([
            {"period":"today","spend":"1.23","tokens":1245,"prepaid":null},
            {"period":"week","spend":"2.08","tokens":1345,"prepaid":null},
            {"period":"month","spend":"1.23","tokens":1245,"prepaid":null},
            {"period":"last_30_days","spend":"10.98","tokens":2200001245_u64,"prepaid":null},
        ])
    );
}

#[tokio::test]
async fn deepinfra_reuses_the_month_on_its_thirtieth_day() {
    // January 30 at noon UTC. Both periods begin on January 1.
    let snapshot = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(json!({"stripe_balance":-10,"recent":0}))),
            (
                "https://api.deepinfra.com/payment/usage?from=1735689600&to=1738238400",
                Ok(json!({"months":[{"interval":interval(1735689600,1738238400),"total_cost":815}]})),
            ),
            (
                "https://api.deepinfra.com/payment/usage?from=1737936000&to=1738238400",
                Err(ProviderError::RateLimited),
            ),
        ],
        1738238400,
    )
    .await
    .unwrap();
    let rows = &snapshot["items"][1]["value"]["rows"];
    assert_eq!(rows[2]["spend"], "8.15");
    assert_eq!(rows[3]["spend"], "8.15");
}

#[tokio::test]
async fn deepinfra_checks_coverage_across_three_split_months_on_march_first() {
    let march = json!({"interval":interval(1740787200,1740830400),"total_cost":300,"items":[{"pricing_type":"tokens","units":10}]});
    let february = json!({"interval":interval(1738368000,1740787200),"total_cost":200,"items":[{"pricing_type":"tokens","units":20}]});
    let january = json!({"total_cost":100,"interval":interval(1738281600,1738368000),
        "items":[{"pricing_type":"tokens","units":30}]});
    let week = json!({"total_cost":50,"interval":interval(1740355200,1740787200)});
    for complete in [false, true] {
        let mut months = vec![march.clone(), february.clone()];
        if complete {
            months.push(january.clone());
        }
        let snapshot = run_at(
            "deepinfra",
            &[],
            vec![
                (DEEP_BALANCE, Ok(json!({"stripe_balance":-10,"recent":0}))),
                (
                    "https://api.deepinfra.com/payment/usage?from=1740787200&to=1740830400",
                    Ok(json!({"months":[march]})),
                ),
                (
                    "https://api.deepinfra.com/payment/usage?from=1740355200&to=1740830400",
                    Ok(json!({"months":[march,week]})),
                ),
                (
                    "https://api.deepinfra.com/payment/usage?from=1738281600&to=1740830400",
                    Ok(json!({"months":months})),
                ),
            ],
            1740830400,
        )
        .await
        .unwrap();
        let rows = &snapshot["items"][1]["value"]["rows"];
        assert_eq!(rows[1]["spend"], "3.50");
        if complete {
            assert_eq!(rows[3]["spend"], "6.00");
            assert_eq!(rows[3]["tokens"], 60);
        } else {
            assert!(rows[3]["spend"].is_null() && rows[3]["tokens"].is_null());
        }
    }
}

#[tokio::test]
async fn deepinfra_rejects_a_full_month_returned_for_a_shorter_period() {
    // Wednesday, 2025-01-08 noon UTC
    let week = "https://api.deepinfra.com/payment/usage?from=1736121600&to=1736337600";
    let day = "https://api.deepinfra.com/payment/usage?from=1736294400&to=1736337600";
    let monthly = json!({"months":[{"period":"2025.01","total_cost":1200,
        "interval":interval(1735689600,1736337600),"items":[{"pricing_type":"unknown","units":500}]}]});
    let daily = json!({"months":[{"period":"2025.01","total_cost":0,
        "interval":interval(1736294400,1736337600),"items":[{"pricing_type":"tokens","units":0}]}]});
    let snapshot = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(json!({"stripe_balance":-1,"recent":3.5}))),
            (
                "https://api.deepinfra.com/payment/usage?from=1735689600&to=1736337600",
                Ok(monthly.clone()),
            ),
            (week, Ok(monthly)),
            (day, Ok(daily)),
            (
                "https://api.deepinfra.com/payment/usage?from=1733788800&to=1736337600",
                Ok(json!({"months":[]})),
            ),
        ],
        1736337600,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["items"][0]["label"], "Amount owed");
    assert_eq!(snapshot["items"][0]["value"]["amount"], "2.5");
    let rows = &snapshot["items"][1]["value"]["rows"];
    assert_eq!(rows[0]["tokens"], 0);
    assert_eq!(rows[0]["spend"], "0.00");
    assert!(rows[1]["spend"].is_null());
    assert_eq!(rows[2]["spend"], "12.00");
    assert!(rows[2]["tokens"].is_null());
    assert!(rows[3]["spend"].is_null());
    assert_eq!(snapshot["warnings"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn deepinfra_rejects_gaps_overlaps_and_truncated_ranges() {
    let start = 1735689600;
    let end = 1735732800;
    for (second_start, second_end) in [(start + 59, end), (start + 61, end), (start + 60, end - 1)]
    {
        let months = json!([
            {"interval":interval(start,start + 60),"total_cost":5},
            {"interval":interval(second_start,second_end),"total_cost":10}
        ]);
        let snapshot = run_at(
            "deepinfra",
            &[],
            vec![
                (DEEP_BALANCE, Ok(json!({"stripe_balance":-10,"recent":0}))),
                (NEW_YEAR_MONTH, Ok(json!({"months":months}))),
                (NEW_YEAR_WEEK, Err(ProviderError::Network)),
            ],
            end,
        )
        .await
        .unwrap();
        assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["items"][0]["id"], "balance");
    }
}

#[tokio::test]
async fn deepinfra_distinguishes_missing_credit_zero_and_billing_permissions() {
    let snapshot = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(json!({"stripe_balance":-6}))),
            (
                NEW_YEAR_MONTH,
                Ok(json!({"months":[{"interval":interval(1735689600,1735732800),"total_cost":10}]})),
            ),
            (NEW_YEAR_WEEK, Err(ProviderError::Network)),
        ],
        1735732800,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["items"][0]["value"]["type"], "usage");
    assert_eq!(snapshot["items"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["warnings"][0], "Prepaid balance unavailable.");
    let zero = run_at(
        "deepinfra",
        &[],
        vec![
            (DEEP_BALANCE, Ok(json!({"stripe_balance":-5,"recent":5}))),
            (NEW_YEAR_MONTH, Err(ProviderError::Unauthorized)),
        ],
        1735732800,
    )
    .await
    .unwrap();
    assert_eq!(zero["items"][0]["value"]["amount"], "0");
    assert!(
        zero["warnings"][0]
            .as_str()
            .unwrap()
            .contains("billing:read")
    );
    let denied = run(
        "deepinfra",
        &[],
        vec![(DEEP_BALANCE, Err(ProviderError::Unauthorized))],
    )
    .await
    .unwrap_err();
    assert!(denied.message().contains("billing:read"));
    assert_eq!(
        run(
            "deepinfra",
            &[],
            vec![(DEEP_BALANCE, Err(ProviderError::RateLimited))]
        )
        .await,
        Err(ProviderError::RateLimited)
    );
}

#[tokio::test]
async fn together_shares_previous_month_data_across_the_week_and_last_30_days() {
    let current =
        "https://api.together.ai/v1/org/billing/usage?month=2025-01&granularity=hour&limit=100";
    let prior =
        "https://api.together.ai/v1/org/billing/usage?month=2024-12&granularity=day&limit=100";
    let january = json!({"billing_period":"2025-01","currency":"USD","data":[
        {"start_time":"2025-01-01T01:00:00Z","line_items":[{"cost":"3.75","applied_credit":{"type":"PREPAID"}}]},
        {"start_time":"2025-01-02T01:00:00Z","line_items":[{"cost":"2.50"}]}
    ]});
    let december = json!({"billing_period":"2024-12","currency":"USD","data":[
        {"start_time":"2024-12-03T00:00:00Z","line_items":[{"cost":"900.00"}]},
        {"start_time":"2024-12-04T00:00:00Z","line_items":[{"cost":"2.00","applied_credit":{"type":"PREPAID"}}]},
        {"start_time":"2024-12-29T00:00:00Z","line_items":[{"cost":"410.00"}]},
        {"start_time":"2024-12-30T00:00:00Z","line_items":[{"cost":"1.25","applied_credit":{"type":"PREPAID"}}]}
    ]});
    let snapshot = run_at(
        "together",
        &[],
        vec![(current, Ok(january.clone())), (prior, Ok(december))],
        1735819200,
    )
    .await
    .unwrap();
    assert_eq!(snapshot["items"][0]["value"]["amount"], "6.25");
    let rows = &snapshot["items"][1]["value"]["rows"];
    assert_eq!(rows[0]["spend"], "2.50");
    assert!(rows[0]["prepaid"].is_null());
    assert_eq!(rows[1]["spend"], "7.50");
    assert_eq!(rows[1]["prepaid"], "5.00");
    assert_eq!(rows[2]["spend"], "6.25");
    assert_eq!(rows[2]["prepaid"], "3.75");
    assert_eq!(rows[3]["period"], "last_30_days");
    assert_eq!(rows[3]["spend"], "419.50");
    assert_eq!(rows[3]["prepaid"], "7.00");
    let partial = run_at(
        "together",
        &[],
        vec![(current, Ok(january)), (prior, Err(ProviderError::Network))],
        1735819200,
    )
    .await
    .unwrap();
    assert!(partial["items"][1]["value"]["rows"][1]["spend"].is_null());
    assert_eq!(partial["items"][1]["value"]["rows"][2]["spend"], "6.25");
    assert!(partial["items"][1]["value"]["rows"][3]["spend"].is_null());
    assert_eq!(partial["warnings"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn together_keeps_a_complete_week_when_the_30_day_window_needs_a_third_month() {
    let march =
        "https://api.together.ai/v1/org/billing/usage?month=2025-03&granularity=hour&limit=100";
    let feb =
        "https://api.together.ai/v1/org/billing/usage?month=2025-02&granularity=day&limit=100";
    let jan =
        "https://api.together.ai/v1/org/billing/usage?month=2025-01&granularity=day&limit=100";
    let report = |month: &str, day: &str, cost: &str| {
        json!({
            "billing_period":month, "currency":"USD",
            "data":[{"start_time":format!("{month}-{day}T00:00:00Z"), "line_items":[{"cost":cost}]}]
        })
    };
    for complete in [false, true] {
        let oldest = if complete {
            Ok(report("2025-01", "31", "1.50"))
        } else {
            Err(ProviderError::Unavailable)
        };
        let snapshot = run_at(
            "together",
            &[],
            vec![
                (march, Ok(report("2025-03", "01", "4.00"))),
                (feb, Ok(report("2025-02", "28", "2.00"))),
                (jan, oldest),
            ],
            1740830400,
        )
        .await
        .unwrap();
        let rows = &snapshot["items"][1]["value"]["rows"];
        assert_eq!(rows[1]["spend"], "6.00");
        assert_eq!(rows[2]["spend"], "4.00");
        if complete {
            assert_eq!(rows[3]["spend"], "7.50");
        } else {
            assert!(rows[3]["spend"].is_null());
        }
    }
}

#[tokio::test]
async fn fireworks_daily_buckets_preserve_the_prior_thirty_days_and_distinguish_currencies() {
    let url = "https://api.fireworks.ai/v1/accounts/sample/billing/summary?startTime=2024-12-09T00%3A00%3A00Z&endTime=2025-01-09T00%3A00%3A00Z&granularity=DAILY";
    let cost =
        |units: &str, currency: &str| json!({"totalCost":{"currencyCode":currency,"units":units}});
    let data = json!({"lineItems":[cost("18","USD"),cost("5","CNY")],"usageBuckets":[
        {"startTime":"2024-12-09T00:00:00Z","lineItems":[cost("6","USD")]},
        {"startTime":"2024-12-10T00:00:00Z","lineItems":[cost("2","USD")]},
        {"startTime":"2024-12-31T00:00:00Z","lineItems":[cost("4","USD")]},
        {"startTime":"2025-01-03T00:00:00Z","lineItems":[cost("3","USD"),cost("5","CNY")]},
        {"startTime":"2025-01-06T00:00:00Z","lineItems":[cost("2","USD")]},
        {"startTime":"2025-01-08T00:00:00Z","lineItems":[cost("1","USD")]}
    ]});
    let snapshot = run_at(
        "fireworks",
        &[("account_slug", "sample")],
        vec![(url, Ok(data))],
        1736337600,
    )
    .await
    .unwrap();
    let items = &snapshot["items"];
    assert_eq!(items[0]["value"]["currency"], "CNY");
    assert_eq!(items[1]["value"]["rows"][2]["spend"], "5");
    assert!(items[1]["value"]["rows"][0]["spend"].is_null());
    assert_eq!(items[2]["value"]["amount"], "17");
    assert_eq!(items[2]["period"], "30 days through yesterday");
    let rows = &items[3]["value"]["rows"];
    assert_eq!(rows[0]["spend"], "1");
    assert_eq!(rows[1]["spend"], "3");
    assert_eq!(rows[2]["spend"], "6");
    assert_eq!(rows[3]["spend"], "12");
}
