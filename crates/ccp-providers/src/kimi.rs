//! Kimi Code subscription usage is separate from Moonshot Open Platform billing.
use crate::{
    registry::{api_key, decimal},
    *,
};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;

pub struct KimiCode;

#[async_trait]
impl Provider for KimiCode {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        const {
            &ProviderDescriptor {
                id: "kimi",
                name: "Kimi Code",
                website: "https://www.kimi.com/",
                dashboard_url: None,
                fields: &[api_key(
                    "Use a Kimi Code subscription key for China. For prepaid API balances, choose Moonshot AI.",
                )],
            }
        }
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        let body = match ctx.http.get("https://api.kimi.com/coding/v1/usages").await {
            Err(ProviderError::Unauthorized) => {
                return Err(ProviderError::Account(
                    "Check your Kimi Code China subscription key. For prepaid API balances, add Moonshot AI in Providers.",
                ));
            }
            result => result?,
        };
        let mut snapshot = ProviderSnapshot::default();
        let five_hour = body["limits"].as_array().and_then(|limits| {
            limits
                .iter()
                .find(|entry| is_five_hours(&entry["window"]))
                .map(|entry| &entry["detail"])
        });
        let ratios = &body["usages"];
        // Prefer counters when both formats are present. Some accounts report a
        // zero ratio even when their counters show usage in the same window.
        for (id, label, counters, ratio) in [
            ("5h", "5-hour", five_hour, &ratios["limit_5h"]),
            ("7d", "Weekly", body.get("usage"), &ratios["limit_7d"]),
            (
                "month_total",
                "Monthly · Total",
                None,
                &ratios["limit_month_total"],
            ),
            (
                "month_code",
                "Monthly · Code",
                None,
                &ratios["limit_month_code"],
            ),
        ] {
            let Some(value) = counters.and_then(quota).or_else(|| percentage(ratio)) else {
                continue;
            };
            let mut item = MetricItem::new(
                id,
                label,
                value,
                Presentation::Bar {
                    direction: BarDirection::Remaining,
                },
            );
            item.reset_at_ms = counters.and_then(reset).or_else(|| reset(ratio));
            snapshot.items.push(item);
        }
        extra_usage(&body["boosterWallet"], &mut snapshot);
        if snapshot.items.is_empty() {
            return Err(ProviderError::InvalidResponse);
        }
        Ok(snapshot)
    }
}

fn is_five_hours(window: &Value) -> bool {
    let Some(unit) = window["timeUnit"].as_str() else {
        return false;
    };
    let duration = match unit {
        "TIME_UNIT_MINUTE" | "minute" => 300,
        "TIME_UNIT_HOUR" | "hour" => 5,
        _ => return false,
    };
    decimal(&window["duration"]) == Ok(Decimal::from(duration))
}

fn quota(detail: &Value) -> Option<MetricValue> {
    let limit = decimal(&detail["limit"])
        .ok()
        .filter(|n| *n > Decimal::ZERO)?;
    let used = if detail["used"].is_null() {
        let remaining = decimal(&detail["remaining"])
            .ok()?
            .clamp(Decimal::ZERO, limit);
        limit - remaining
    } else {
        decimal(&detail["used"])
            .ok()
            .filter(|n| *n >= Decimal::ZERO)?
    };
    Some(MetricValue::Quota {
        used,
        limit,
        unit: "units".into(),
    })
}

fn percentage(entry: &Value) -> Option<MetricValue> {
    let ratio = decimal(&entry["used_ratio"]).ok()?.to_f64()?;
    (0.0..=1.0)
        .contains(&ratio)
        .then_some(MetricValue::Percentage {
            used_pct: ratio * 100.0,
        })
}

fn reset(detail: &Value) -> Option<i64> {
    ["resetTime", "resetAt", "reset_time", "reset_at"]
        .iter()
        .find_map(|&key| {
            let value = detail.get(key)?;
            if let Some(text) = value.as_str()
                && let Ok(date) = OffsetDateTime::parse(text, &Rfc3339)
            {
                return Some((date.unix_timestamp_nanos() / 1_000_000) as i64);
            }
            let timestamp = value.as_i64().or_else(|| value.as_str()?.parse().ok())?;
            Some(if timestamp < 100_000_000_000 {
                timestamp.checked_mul(1000)?
            } else {
                timestamp
            })
        })
        .filter(|t| (1..=253402300799999).contains(t))
}

// Extra Usage is optional add-on spending. It never determines a plan quota.
fn extra_usage(wallet: &Value, snapshot: &mut ProviderSnapshot) {
    let used = &wallet["monthlyUsed"];
    let cap = &wallet["monthlyChargeLimit"];
    let currency = |v: &Value| v["currency"].as_str().map(str::to_owned);
    let code = currency(used)
        .or_else(|| currency(cap))
        .unwrap_or_else(|| "CNY".into());
    if !matches!(code.as_str(), "CNY" | "USD") || currency(cap).is_some_and(|c| c != code) {
        return;
    }
    let cents = |v: &Value| {
        decimal(v.get("priceInCents").unwrap_or(v))
            .ok()
            .filter(|amount| *amount >= Decimal::ZERO)
            .map(|n| n / Decimal::ONE_HUNDRED)
    };
    if let Some(enabled) = wallet["enabled"].as_bool() {
        snapshot.items.push(MetricItem::new(
            "extra_enabled",
            "Extra Usage",
            MetricValue::Text {
                text: if enabled { "Enabled" } else { "Disabled" }.into(),
            },
            Presentation::Badge,
        ));
    }
    let balance = &wallet["balance"];
    if balance["type"] == "BOOSTER"
        && let Ok(left) = decimal(&balance["amountLeft"])
        && left >= Decimal::ZERO
    {
        // The balance uses millionths of a cent, unlike monthlyUsed.
        snapshot.items.push(MetricItem::money(
            "extra_balance",
            "Extra Usage balance",
            left / Decimal::from(100_000_000),
            &code,
            Presentation::Row,
        ));
    }
    if let Some(spent) = cents(used) {
        let label = "Extra Usage this month";
        let item = match cents(cap) {
            Some(limit)
                if limit > Decimal::ZERO && wallet["monthlyChargeLimitEnabled"] != false =>
            {
                MetricItem::new(
                    "extra_spend",
                    label,
                    MetricValue::Budget {
                        spent,
                        limit,
                        currency: code,
                    },
                    Presentation::Row,
                )
            }
            _ => MetricItem::money("extra_spend", label, spent, &code, Presentation::Row),
        };
        snapshot.items.push(item);
    }
}
