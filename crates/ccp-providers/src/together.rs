// https://docs.together.ai/reference/org-billing-usage
use crate::{
    ProviderError::InvalidResponse,
    registry::{api_key, decimal},
    *,
};
use rust_decimal::Decimal;
use std::collections::HashSet;
use time::{Date, UtcOffset, format_description::well_known::Rfc3339};
use url::Url;

pub struct Together;

#[async_trait]
impl Provider for Together {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        const {
            &ProviderDescriptor {
                id: "together",
                name: "Together AI",
                website: "https://www.together.ai/",
                dashboard_url: Some("https://api.together.ai/"),
                fields: &[api_key(
                    "Organization API key required. Project keys cannot read billing usage.",
                )],
            }
        }
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        let today = ctx.now.date();
        let month = UsagePeriod::Month.start(today);
        let mut report = billing(ctx.http, month, "hour").await?;
        let mut snapshot = ProviderSnapshot::default();
        let mut spend = MetricItem::money(
            "spend",
            "Organization spend",
            report.total.spend,
            "USD",
            Presentation::Hero,
        );
        spend.period = Some(format!(
            "{:04}-{:02} UTC · completed hours",
            month.year(),
            month.month() as u8
        ));
        snapshot.items.push(spend);

        // An undated page still supports the original monthly totals, but
        // none of its charges can safely be assigned to a day or week.
        if report.missing_time {
            if let Some(covered) = report.total.prepaid {
                snapshot.items.push(MetricItem::money(
                    "prepaid_used",
                    "Paid from prepaid credits",
                    covered,
                    "USD",
                    Presentation::Row,
                ));
            }
            return Ok(snapshot);
        }

        // The hourly report covers the current month. One daily report
        // per earlier month covers both the week and the rolling window.
        let mut covered_from = month;
        let start = UsagePeriod::Last30Days.start(today);
        for date in billing_months(start, today).into_iter().skip(1) {
            match billing(ctx.http, date, "day").await {
                Ok(prior) if !prior.missing_time => {
                    report.days.extend(prior.days);
                    covered_from = date;
                }
                _ => {
                    snapshot
                        .warnings
                        .push("Earlier billing data is unavailable. Some periods are omitted.");
                    break;
                }
            }
        }
        let mut rows = Vec::new();
        for period in UsagePeriod::ALL {
            let mut row = UsageRow::new(period);
            let start = period.start(today);
            if start >= covered_from {
                let mut entries = report.days.range(start..=today);
                if let Some((_, &first)) = entries.next() {
                    let mut cost = first;
                    for (_, entry) in entries {
                        cost.add(*entry)?;
                    }
                    row.spend = Some(cost.spend);
                    row.prepaid = cost.prepaid;
                }
            }
            rows.push(row);
        }
        if rows.iter().any(|row| row.spend.is_some()) {
            snapshot.items.push(MetricItem::usage("USD", rows));
        }
        Ok(snapshot)
    }
}

#[derive(Clone, Copy, Default)]
struct Cost {
    spend: Decimal,
    prepaid: Option<Decimal>,
}

impl Cost {
    fn add(&mut self, other: Cost) -> Result<()> {
        self.spend = self.spend.checked_add(other.spend).ok_or(InvalidResponse)?;
        if let Some(prepaid) = other.prepaid {
            self.prepaid = Some(
                self.prepaid
                    .unwrap_or_default()
                    .checked_add(prepaid)
                    .ok_or(InvalidResponse)?,
            );
        }
        Ok(())
    }
}

#[derive(Default)]
struct Report {
    total: Cost,
    days: BTreeMap<Date, Cost>,
    missing_time: bool,
}

async fn billing(http: &dyn Http, start: Date, granularity: &str) -> Result<Report> {
    let month = format!("{:04}-{:02}", start.year(), start.month() as u8);
    let mut url = Url::parse("https://api.together.ai/v1/org/billing/usage").unwrap();
    url.query_pairs_mut().extend_pairs([
        ("month", month.as_str()),
        ("granularity", granularity),
        ("limit", "100"),
    ]);
    let mut seen = HashSet::new();
    let mut page = url.clone();
    let mut report = Report::default();
    loop {
        let body = match http.get(page.as_str()).await {
            Err(ProviderError::Unauthorized) => {
                return Err(ProviderError::Account(
                    "Together denied billing access. Use a valid organization API key. Project keys cannot read billing, even for admins.",
                ));
            }
            result => result?,
        };
        if body["currency"] != "USD" || body["billing_period"] != month {
            return Err(InvalidResponse);
        }
        for window in body["data"].as_array().ok_or(InvalidResponse)? {
            let date = window["start_time"]
                .as_str()
                .and_then(|s| OffsetDateTime::parse(s, &Rfc3339).ok())
                .map(|t| t.to_offset(UtcOffset::UTC).date())
                .filter(|d| (d.year(), d.month()) == (start.year(), start.month()));
            let mut cost = Cost::default();
            for item in window["line_items"].as_array().ok_or(InvalidResponse)? {
                let amount = decimal(&item["cost"])?;
                cost.add(Cost {
                    spend: amount,
                    prepaid: (item["applied_credit"]["type"] == "PREPAID").then_some(amount),
                })?;
            }
            report.total.add(cost)?;
            match date {
                Some(day) => report.days.entry(day).or_default().add(cost)?,
                None => report.missing_time = true,
            }
        }
        if body["next_cursor"].is_null() {
            break;
        }
        let cursor = body["next_cursor"].as_str().ok_or(InvalidResponse)?;
        if cursor.is_empty()
            || cursor.len() > 4096
            || seen.len() >= 16
            || !seen.insert(cursor.to_owned())
        {
            return Err(InvalidResponse);
        }
        page = url.clone();
        page.query_pairs_mut().append_pair("after", cursor);
    }
    Ok(report)
}
