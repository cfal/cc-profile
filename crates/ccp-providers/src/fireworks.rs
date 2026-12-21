use crate::{
    ProviderError::{Account, InvalidResponse},
    registry::api_key,
    *,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::HashSet;
use time::{Date, Duration, UtcOffset, format_description::well_known::Rfc3339};
use url::Url;

pub struct Fireworks;
const ACCOUNTS: &str = "https://api.fireworks.ai/v1/accounts";

fn valid_slug(slug: &str) -> bool {
    !matches!(slug, "" | "." | "..")
        && slug.len() <= 256
        && slug
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountPage {
    #[serde(default)]
    accounts: Vec<VisibleAccount>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
struct VisibleAccount {
    #[serde(rename = "accountId")]
    account_id: Option<String>,
    id: Option<String>,
    name: Option<String>,
}

// A suspended account can block even account discovery. Keep provider text
// (which may identify the account) out of the dashboard.
async fn get(http: &dyn Http, url: &str) -> Result<serde_json::Value> {
    match http.get(url).await {
        Err(ProviderError::PreconditionFailed) => Err(Account(
            "Fireworks blocked this request (HTTP 412). Check Billing for a suspension due to the monthly spending limit or an unpaid invoice.",
        )),
        result => result,
    }
}

async fn discover(http: &dyn Http) -> Result<String> {
    let mut slug = None;
    let mut seen = HashSet::new();
    let mut url = Url::parse(ACCOUNTS).unwrap();
    loop {
        let page: AccountPage =
            serde_json::from_value(get(http, url.as_str()).await?).map_err(|_| InvalidResponse)?;
        for account in page.accounts {
            let name = [account.account_id, account.id, account.name]
                .into_iter()
                .flatten()
                .find(|s| !s.trim().is_empty())
                .ok_or(InvalidResponse)?;
            let next = name
                .trim()
                .rsplit('/')
                .next()
                .filter(|s| valid_slug(s))
                .ok_or(InvalidResponse)?;
            if slug.as_deref().is_some_and(|s| s != next) {
                return Err(Account(
                    "Multiple Fireworks accounts are visible. Enter an account slug.",
                ));
            }
            slug = Some(next.to_owned());
        }
        let Some(token) = page.next_page_token.filter(|t| !t.is_empty()) else {
            return slug.ok_or(Account("No Fireworks account is visible to this key."));
        };
        if token.len() > 4096 || seen.len() >= 99 || !seen.insert(token.clone()) {
            return Err(InvalidResponse);
        }
        url.query_pairs_mut()
            .clear()
            .append_pair("pageToken", &token);
    }
}

#[derive(Deserialize)]
struct Cost {
    #[serde(rename = "currencyCode")]
    currency: String,
    units: Option<String>,
    nanos: Option<i32>,
}

#[async_trait]
impl Provider for Fireworks {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        const {
            &ProviderDescriptor {
                id: "fireworks",
                name: "Fireworks AI",
                website: "https://fireworks.ai/",
                dashboard_url: Some("https://app.fireworks.ai/"),
                fields: &[
                    api_key("Reports daily rated spending and the prior 30 days."),
                    ConfigField {
                        key: "account_slug",
                        label: "Account slug",
                        kind: FieldType::Text,
                        required: false,
                        hint: "Optional when the key can access only one account.",
                    },
                ],
            }
        }
    }

    fn validate(&self, config: &Config) -> Result<()> {
        self.descriptor().validate(config)?;
        if config.get("account_slug").is_some_and(|s| !valid_slug(s)) {
            return Err(ProviderError::InvalidConfig(
                "Invalid Fireworks account slug.",
            ));
        }
        Ok(())
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        // Never replace an explicit selection with another account on an error.
        let slug = match ctx.config.get("account_slug") {
            Some(s) if valid_slug(s) => s.clone(),
            Some(_) => return Err(InvalidResponse),
            None => discover(ctx.http).await?,
        };
        let mut url = Url::parse(&format!("{ACCOUNTS}/{slug}/billing/summary"))
            .map_err(|_| InvalidResponse)?;
        // The billing API uses calendar dates and an exclusive end. Include
        // today for the table and keep the prior 30 complete days as the headline.
        let today = ctx.now.date();
        let start = today - Duration::days(30);
        for (field, date) in [("startTime", start), ("endTime", today + Duration::DAY)] {
            url.query_pairs_mut().append_pair(
                field,
                &date
                    .midnight()
                    .assume_utc()
                    .format(&Rfc3339)
                    .map_err(|_| InvalidResponse)?,
            );
        }
        url.query_pairs_mut().append_pair("granularity", "DAILY");
        let body = get(ctx.http, url.as_str()).await?;
        let totals = costs(body["lineItems"].as_array().ok_or(InvalidResponse)?)?;
        let days = daily(&body["usageBuckets"], start, today);
        if totals.is_empty() {
            return Err(Account(
                "No rated costs reported. Check the account slug and billing activity.",
            ));
        }
        let mut snapshot = ProviderSnapshot::default();
        for (currency, mut amount) in totals {
            if let Some(today_cost) = days
                .as_ref()
                .and_then(|days| days.get(&today))
                .and_then(|values| values.get(&currency))
            {
                amount = amount.checked_sub(*today_cost).ok_or(InvalidResponse)?;
            }
            let mut item = MetricItem::money(
                &format!("spend_{currency}"),
                "Rated spend",
                amount,
                &currency,
                Presentation::Hero,
            );
            item.period = Some(
                if days.is_some() {
                    "30 days through yesterday"
                } else {
                    "Prior 30 days + today"
                }
                .into(),
            );
            snapshot.items.push(item);
            if let Some(days) = &days {
                let mut rows = Vec::new();
                for period in UsagePeriod::ALL {
                    let mut row = UsageRow::new(period);
                    for (_, values) in days.range(period.start(today)..=today) {
                        if let Some(value) = values.get(&currency) {
                            row.spend = Some(
                                row.spend
                                    .unwrap_or_default()
                                    .checked_add(*value)
                                    .ok_or(InvalidResponse)?,
                            );
                        }
                    }
                    rows.push(row);
                }
                if rows.iter().any(|row| row.spend.is_some()) {
                    snapshot.items.push(MetricItem::usage(&currency, rows));
                }
            }
        }
        Ok(snapshot)
    }
}

type Costs = BTreeMap<String, Decimal>;

fn daily(buckets: &serde_json::Value, start: Date, today: Date) -> Option<BTreeMap<Date, Costs>> {
    let mut days = BTreeMap::new();
    for bucket in buckets.as_array()? {
        let day = OffsetDateTime::parse(bucket["startTime"].as_str()?, &Rfc3339)
            .ok()?
            .to_offset(UtcOffset::UTC)
            .date();
        let items = bucket["lineItems"].as_array()?;
        if !(start..=today).contains(&day) || days.insert(day, costs(items).ok()?).is_some() {
            return None;
        }
    }
    (!days.is_empty()).then_some(days)
}

fn costs(items: &[serde_json::Value]) -> Result<Costs> {
    let mut totals = BTreeMap::new();
    for item in items {
        if !item.is_object() {
            return Err(InvalidResponse);
        }
        if item["totalCost"].is_null() {
            continue;
        }
        let cost: Cost =
            serde_json::from_value(item["totalCost"].clone()).map_err(|_| InvalidResponse)?;
        if cost.nanos.is_none() && cost.units.is_none() {
            return Err(InvalidResponse);
        }
        let units = cost
            .units
            .as_deref()
            .unwrap_or("0")
            .parse::<i64>()
            .map_err(|_| InvalidResponse)?;
        let nanos = cost.nanos.unwrap_or(0);
        if nanos.unsigned_abs() >= 1_000_000_000
            || (units < 0 && nanos > 0)
            || (units > 0 && nanos < 0)
        {
            return Err(InvalidResponse);
        }
        let amount = Decimal::from(units) + Decimal::new(nanos.into(), 9);
        let total = totals.entry(cost.currency).or_insert(Decimal::ZERO);
        *total = total.checked_add(amount).ok_or(InvalidResponse)?;
    }
    Ok(totals)
}
