use crate::{ProviderError::InvalidResponse, Result};
use rust_decimal::Decimal;
use serde::Serialize;
use std::collections::HashSet;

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

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MetricValue {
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
            let currency_ok = |c: &str| c.len() == 3 && c.bytes().all(|b| b.is_ascii_uppercase());
            let valid = match &item.value {
                Percentage { used_pct } => (0.0..=100.0).contains(used_pct),
                Quota { limit, used, .. } => *limit > Decimal::ZERO && *used >= Decimal::ZERO,
                Budget {
                    limit, currency, ..
                } => *limit > Decimal::ZERO && currency_ok(currency),
                Money { currency, .. } => !bar && currency_ok(currency),
                Count { .. } | Text { .. } => !bar,
            };
            if !valid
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
