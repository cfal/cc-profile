// https://docs.deepinfra.com/api-reference/billing/{get-checklist,usage}
use crate::{
    ProviderError::{Account, InvalidResponse, RateLimited, Unauthorized},
    registry::{api_key, decimal},
    *,
};
use rust_decimal::Decimal;
use serde_json::Value;
use time::Date;

pub struct DeepInfra;

const CHECKLIST: &str = "https://api.deepinfra.com/payment/checklist?compute_owed=true";
const USAGE: &str = "https://api.deepinfra.com/payment/usage";
const KEY_HINT: &str = "Check your DeepInfra API key and its billing:read permission.";

#[async_trait]
impl Provider for DeepInfra {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        const {
            &ProviderDescriptor {
                id: "deepinfra",
                name: "DeepInfra",
                website: "https://deepinfra.com/",
                dashboard_url: None,
                fields: &[api_key(
                    "Use a key with billing:read permission for account-wide usage and prepaid credit.",
                )],
            }
        }
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        let mut snapshot = ProviderSnapshot::default();
        let balance = ctx.http.get(CHECKLIST).await.and_then(balance);
        match balance {
            Ok(item) => snapshot.items.push(item),
            Err(Unauthorized) => return Err(Account(KEY_HINT)),
            Err(RateLimited) => return Err(RateLimited),
            Err(_) => snapshot.warnings.push("Prepaid balance unavailable."),
        }

        // Fetch the month first. Several calendar periods can have the same
        // start, e.g. Monday's day and week. Never issue duplicate requests.
        let today = ctx.now.date();
        let month = UsagePeriod::Month.start(today);
        let mut totals = BTreeMap::new();
        for period in [UsagePeriod::Month, UsagePeriod::Week, UsagePeriod::Today] {
            let start = period.start(today);
            if totals.contains_key(&start) {
                continue;
            }
            let url = if start == month {
                format!("{USAGE}?from=current")
            } else {
                format!(
                    "{USAGE}?from={}&to={}",
                    start.midnight().assume_utc().unix_timestamp(),
                    ctx.now.unix_timestamp()
                )
            };
            let result = ctx
                .http
                .get(&url)
                .await
                .and_then(|body| usage(&body, start, today));
            totals.insert(start, result);
            if matches!(
                result,
                Err(Unauthorized | RateLimited | ProviderError::Network)
            ) {
                break;
            }
        }
        let mut rows = Vec::new();
        for period in UsagePeriod::ALL {
            let mut row = UsageRow::new(period);
            if let Some(Ok((spend, tokens))) = totals.get(&period.start(today)) {
                row.spend = Some(*spend);
                row.tokens = *tokens;
            }
            rows.push(row);
        }
        if rows.iter().any(|row| row.spend.is_some()) {
            snapshot.items.push(MetricItem::usage("USD", rows));
        }
        if let Some(error) = totals.values().find_map(|result| result.err()) {
            let error = match error {
                Unauthorized => Account(KEY_HINT),
                _ => error,
            };
            if snapshot.items.is_empty() {
                return Err(error);
            }
            snapshot.warnings.push(match error {
                InvalidResponse => "Some usage periods are unavailable.",
                _ => error.message(),
            });
        }
        Ok(snapshot)
    }
}

fn balance(body: Value) -> Result<MetricItem> {
    // The signed ledger and uninvoiced usage are both USD. Neither scoped
    // promotional credits nor the spending limit are part of this wallet.
    let owed = decimal(&body["stripe_balance"])?
        .checked_add(decimal(&body["recent"])?)
        .ok_or(InvalidResponse)?;
    let (id, label) = if owed > Decimal::ZERO {
        ("owed", "Amount owed")
    } else {
        ("balance", "Prepaid remaining")
    };
    Ok(MetricItem::money(
        id,
        label,
        owed.abs(),
        "USD",
        Presentation::Hero,
    ))
}

fn billing_month(date: Date) -> String {
    format!("{:04}.{:02}", date.year(), date.month() as u8)
}

// The API splits ranges at month boundaries. A whole-month response to a
// shorter query must never appear under Today or This week.
fn usage(body: &Value, start: Date, today: Date) -> Result<(Decimal, Option<u64>)> {
    let months = body["months"].as_array().ok_or(InvalidResponse)?;
    let first = UsagePeriod::Month.start(today);
    let mut expected = vec![start];
    if start < first {
        expected.push(first);
    }
    if months.len() != expected.len() {
        return Err(InvalidResponse);
    }
    let mut cents = 0_i64;
    let mut tokens = Some(0_u64);
    for date in expected {
        let period = billing_month(date);
        let part = months
            .iter()
            .find(|m| m["period"] == period)
            .ok_or(InvalidResponse)?;
        if date.day() != 1
            && part["interval"]["fr"].as_i64()
                != Some(date.midnight().assume_utc().unix_timestamp() * 1000)
        {
            return Err(InvalidResponse);
        }
        cents = cents
            .checked_add(part["total_cost"].as_i64().ok_or(InvalidResponse)?)
            .ok_or(InvalidResponse)?;
        tokens = tokens.and_then(|n| n.checked_add(token_count(&part["items"])?));
    }
    Ok((Decimal::new(cents, 2), tokens))
}

// Usage units can also be seconds, images, characters, or discounts.
fn token_count(items: &Value) -> Option<u64> {
    let mut total = None;
    for item in items.as_array()? {
        match item["pricing_type"].as_str()? {
            "tokens"
            | "input_tokens"
            | "output_tokens"
            | "cached_input_tokens"
            | "cached_tokens" => {
                total = Some(
                    total
                        .unwrap_or(0_u64)
                        .checked_add(item["units"].as_u64()?)?,
                );
            }
            "time"
            | "uptime"
            | "input_length"
            | "output_length"
            | "input_character_length"
            | "image_units"
            | "frame_units"
            | "discount" => {}
            _ => return None,
        }
    }
    total
}
