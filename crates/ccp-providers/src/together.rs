// https://docs.together.ai/reference/org-billing-usage
use crate::{
    ProviderError::InvalidResponse,
    registry::{api_key, decimal},
    *,
};
use rust_decimal::Decimal;
use std::collections::HashSet;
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
        // Freeze the billing month across pages, including refreshes spanning midnight UTC.
        let month = format!("{:04}-{:02}", ctx.now.year(), ctx.now.month() as u8);
        let mut url = Url::parse("https://api.together.ai/v1/org/billing/usage").unwrap();
        url.query_pairs_mut().extend_pairs([
            ("month", month.as_str()),
            ("granularity", "hour"),
            ("limit", "100"),
        ]);
        let mut seen = HashSet::new();
        let mut page = url.clone();
        let mut total = Decimal::ZERO;
        let mut prepaid = None;
        loop {
            let body = ctx.http.get(page.as_str()).await?;
            if body["currency"] != "USD" || body["billing_period"] != month {
                return Err(InvalidResponse);
            }
            for window in body["data"].as_array().ok_or(InvalidResponse)? {
                for item in window["line_items"].as_array().ok_or(InvalidResponse)? {
                    let cost = decimal(&item["cost"])?;
                    total = total.checked_add(cost).ok_or(InvalidResponse)?;
                    if item["applied_credit"]["type"] == "PREPAID" {
                        prepaid = Some(
                            prepaid
                                .unwrap_or(Decimal::ZERO)
                                .checked_add(cost)
                                .ok_or(InvalidResponse)?,
                        );
                    }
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
        let mut spend = MetricItem::money(
            "spend",
            "Organization spend",
            total,
            "USD",
            Presentation::Hero,
        );
        spend.period = Some(format!("{month} UTC · completed hours"));
        let mut items = vec![spend];
        if let Some(covered) = prepaid {
            items.push(MetricItem::money(
                "prepaid_used",
                "Paid from prepaid credits",
                covered,
                "USD",
                Presentation::Row,
            ));
        }
        Ok(ProviderSnapshot {
            items,
            ..Default::default()
        })
    }
}
