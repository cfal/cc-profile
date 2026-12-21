use crate::{ProviderError::InvalidResponse, Result};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::HashSet;
use time::{Date, Duration};

#[derive(Default, Debug, Serialize)]
pub struct ProviderSnapshot {
    pub plan: Option<String>,
    pub items: Vec<MetricItem>,
    pub warnings: Vec<&'static str>,
}

#[derive(Debug, Serialize)]
pub struct MetricItem {
    pub id: String,
    pub label: String,
    pub value: MetricValue,
    pub presentation: Presentation,
    pub period: Option<String>,
    pub reset_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsagePeriod {
    Today,
    Week,
    Month,
    #[serde(rename = "last_30_days")]
    Last30Days,
}

impl UsagePeriod {
    pub const ALL: [Self; 4] = [Self::Today, Self::Week, Self::Month, Self::Last30Days];

    pub fn start(self, today: Date) -> Date {
        match self {
            Self::Today => today,
            Self::Week => today - Duration::days(today.weekday().number_days_from_monday().into()),
            Self::Month => today.replace_day(1).unwrap(),
            Self::Last30Days => today - Duration::days(29),
        }
    }
}

/// First included date of each billing month, newest first. A 30-day
/// window ending March 1 can go all the way back to January 31.
pub(crate) fn billing_months(start: Date, today: Date) -> Vec<Date> {
    let mut dates = Vec::new();
    let mut month = UsagePeriod::Month.start(today);
    while month > start {
        dates.push(month);
        month = UsagePeriod::Month.start(month - Duration::DAY);
    }
    dates.push(start);
    dates
}

/// Calendar periods are in UTC. Prepaid is the portion of spend covered by
/// prepaid credit, never the remaining balance.
#[derive(Debug, Serialize)]
pub struct UsageRow {
    pub period: UsagePeriod,
    pub tokens: Option<u64>,
    pub spend: Option<Decimal>,
    pub prepaid: Option<Decimal>,
}

impl UsageRow {
    pub fn new(period: UsagePeriod) -> Self {
        Self {
            period,
            tokens: None,
            spend: None,
            prepaid: None,
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MetricValue {
    Usage {
        currency: String,
        rows: Vec<UsageRow>,
    },
    Money {
        amount: Decimal,
        currency: String,
    },
    Percentage {
        used_pct: f64,
    },
    Quota {
        used: Decimal,
        limit: Decimal,
        unit: String,
    },
    Budget {
        spent: Decimal,
        limit: Decimal,
        currency: String,
    },
    Count {
        value: Decimal,
        unit: String,
    },
    Text {
        text: String,
    },
}

#[derive(Debug, Serialize, Clone, Copy)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Presentation {
    Table,
    Hero,
    Row,
    Badge,
    Bar { direction: BarDirection },
}

#[derive(Debug, Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum BarDirection {
    Used,
    Remaining,
}

impl MetricItem {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        value: MetricValue,
        presentation: Presentation,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            value,
            presentation,
            period: None,
            reset_at_ms: None,
        }
    }

    pub fn money(
        id: &str,
        label: &str,
        amount: Decimal,
        currency: &str,
        presentation: Presentation,
    ) -> Self {
        Self::new(
            id,
            label,
            MetricValue::Money {
                amount,
                currency: currency.into(),
            },
            presentation,
        )
    }

    pub fn usage(currency: &str, rows: Vec<UsageRow>) -> Self {
        Self::new(
            format!("usage_{currency}"),
            "Usage",
            MetricValue::Usage {
                currency: currency.into(),
                rows,
            },
            Presentation::Table,
        )
    }
}

impl ProviderSnapshot {
    /// Validate once at the publishing boundary. A missing reading is never zero.
    pub fn validate(&self) -> Result<()> {
        use MetricValue::*;
        let mut ids = HashSet::new();
        if self.items.is_empty() || self.items.len() > 64 {
            return Err(InvalidResponse);
        }
        for item in &self.items {
            let bar = matches!(item.presentation, Presentation::Bar { .. });
            let table = matches!(item.presentation, Presentation::Table);
            let currency_ok = |c: &str| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase());
            let valid = match &item.value {
                Usage { currency, rows } => {
                    let mut periods = HashSet::new();
                    currency_ok(currency)
                        && rows.iter().all(|row| periods.insert(row.period))
                        && rows.iter().any(|row| {
                            row.spend.is_some() || row.tokens.is_some() || row.prepaid.is_some()
                        })
                }
                Percentage { used_pct } => (0.0..=100.0).contains(used_pct),
                Quota { limit, used, .. } => *limit > Decimal::ZERO && *used >= Decimal::ZERO,
                Budget {
                    limit, currency, ..
                } => *limit > Decimal::ZERO && currency_ok(currency),
                Money { currency, .. } => !bar && currency_ok(currency),
                Count { .. } | Text { .. } => !bar,
            };
            if !valid
                || table != matches!(item.value, Usage { .. })
                || item.id.is_empty()
                || !ids.insert(&item.id)
                || item.label.is_empty()
                || item
                    .reset_at_ms
                    .is_some_and(|v| !(1..=253402300799999).contains(&v))
            {
                return Err(InvalidResponse);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tables_need_distinct_periods_and_at_least_one_reported_value() {
        let mut snapshot = ProviderSnapshot::default();
        let row = || UsageRow::new(UsagePeriod::Today);
        snapshot.items.push(MetricItem::usage("USD", vec![row()]));
        assert!(snapshot.validate().is_err());
        let measured = || UsageRow {
            tokens: Some(0),
            ..row()
        };
        snapshot.items[0] = MetricItem::usage("USD", vec![measured(), row()]);
        assert!(snapshot.validate().is_err());
        snapshot.items[0] = MetricItem::usage("USD", vec![measured()]);
        assert!(snapshot.validate().is_ok());
        snapshot.items[0].presentation = Presentation::Hero;
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn rejects_ambiguous_metrics_and_unbounded_bars() {
        let mut snapshot = ProviderSnapshot::default();
        let money = || MetricItem::money("cash", "Cash", Decimal::ZERO, "USD", Presentation::Hero);
        snapshot.items.push(money());
        assert!(snapshot.validate().is_ok());
        assert_eq!(
            serde_json::to_value(&snapshot).unwrap()["items"][0]["value"]["amount"],
            "0"
        );
        snapshot.items.push(money());
        assert!(snapshot.validate().is_err());
        snapshot.items.pop();
        snapshot.items[0].presentation = Presentation::Bar {
            direction: BarDirection::Remaining,
        };
        assert!(snapshot.validate().is_err());
        snapshot.items[0].value = MetricValue::Percentage { used_pct: f64::NAN };
        assert!(snapshot.validate().is_err());
    }
}
