use crate::{
    ProviderError::InvalidResponse,
    registry::{api_key, decimal},
    *,
};
use serde_json::Value;

pub enum Glm {
    BigModel,
    Zai,
}

#[async_trait]
impl Provider for Glm {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        match self {
            Self::BigModel => {
                const {
                    &ProviderDescriptor {
                        id: "bigmodel",
                        name: "BigModel",
                        website: "https://bigmodel.cn/",
                        dashboard_url: Some("https://bigmodel.cn/coding-plan/personal/usage"),
                        fields: &[api_key(
                            "China mainland personal key. Checks the Coding Plan and CNY balance.",
                        )],
                    }
                }
            }
            Self::Zai => {
                const {
                    &ProviderDescriptor {
                        id: "zai",
                        name: "Z.ai",
                        website: "https://z.ai/",
                        dashboard_url: Some(
                            "https://z.ai/manage-apikey/coding-plan/personal/my-plan",
                        ),
                        fields: &[api_key("International personal GLM Coding Plan key.")],
                    }
                }
            }
        }
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        let cn = matches!(self, Self::BigModel);
        let url = if cn {
            "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
        } else {
            "https://api.z.ai/api/monitor/usage/quota/limit"
        };
        let root = ctx.http.get(url).await?;
        let prepaid_only = cn
            && root["success"] == false
            && root["code"] == 500
            && root["msg"] == "当前用户不存在coding plan";
        let mut snapshot = ProviderSnapshot::default();
        if !prepaid_only {
            if root["success"] != true || root["code"] != 200 {
                return Err(ProviderError::Account(
                    "Could not read the Coding Plan. Check the key and region.",
                ));
            }
            let data = &root["data"];
            snapshot.plan = ["planName", "plan", "plan_type", "packageName", "level"]
                .into_iter()
                .filter_map(|k| data[k].as_str().map(str::trim))
                .find(|s| !s.is_empty() && s.len() <= 96 && !s.chars().any(char::is_control))
                .map(str::to_owned);
            let limits = data["limits"].as_array().ok_or(InvalidResponse)?;
            for limit in limits {
                if let Some(metric) = window(limit, ctx.now.unix_timestamp() * 1000)? {
                    snapshot.items.push(metric);
                }
            }
            if snapshot.items.len() != limits.len() || limits.is_empty() {
                snapshot
                    .warnings
                    .push("Some Coding Plan limits are unavailable.");
            }
        }
        // The console balance is optional and specific to BigModel CN personal accounts.
        if cn {
            match balance(ctx.http).await {
                Ok(item) => snapshot.items.insert(0, item),
                Err(e) if snapshot.items.is_empty() => return Err(e),
                Err(ProviderError::Network) => snapshot.warnings.push(
                    "Could not reach BigModel for the CNY balance. Check the network or proxy.",
                ),
                Err(_) => snapshot.warnings.push("CNY balance unavailable."),
            }
        }
        if snapshot.items.is_empty() {
            return Err(ProviderError::Account(
                "No supported quota windows reported.",
            ));
        }
        Ok(snapshot)
    }
}

async fn balance(http: &dyn Http) -> Result<MetricItem> {
    let root = http
        .get("https://open.bigmodel.cn/api/biz/account/query-customer-account-report")
        .await?;
    if root["success"] != true {
        return Err(InvalidResponse);
    }
    let data = &root["data"];
    let amount = decimal(&data["availableBalance"]).or_else(|_| decimal(&data["balance"]))?;
    Ok(MetricItem::money(
        "balance",
        "Account balance",
        amount,
        "CNY",
        Presentation::Hero,
    ))
}

fn window(raw: &Value, now: i64) -> Result<Option<MetricItem>> {
    let (id, name, unit_name) = match raw["type"].as_str().ok_or(InvalidResponse)? {
        "TOKENS_LIMIT" => ("tokens", "Tokens", "tokens"),
        "CREDIT_LIMIT" => ("credits", "Credits", "credits"),
        "TIME_LIMIT" => ("mcp", "MCP", "requests"),
        _ => return Ok(None),
    };
    let unit = raw["unit"].as_u64().ok_or(InvalidResponse)?;
    let n = raw["number"].as_u64().ok_or(InvalidResponse)?;
    let duration = match (unit, n) {
        (5, 1) if id == "mcp" => "Monthly".to_owned(),
        (1, 1) => "Daily".to_owned(),
        (6, 1) => "Weekly".to_owned(),
        (1, _) => format!("{n}-day"),
        (3, _) => format!("{n}-hour"),
        (5, _) => format!("{n}-minute"),
        (6, _) => format!("{n}-week"),
        _ => String::new(),
    };
    let label = if duration.is_empty() || n == 0 {
        name.into()
    } else {
        format!("{duration} · {name}")
    };
    let count = |key: &str| -> Result<Option<u64>> {
        if raw[key].is_null() {
            Ok(None)
        } else {
            raw[key].as_u64().map(Some).ok_or(InvalidResponse)
        }
    };
    let limit = count("usage")?;
    let current = count("currentValue")?;
    let remaining = count("remaining")?;
    let used_pct = raw["percentage"].as_f64().ok_or(InvalidResponse)?;
    let value = match limit {
        Some(cap) if cap > 0 && (current.is_some() || remaining.is_some()) => {
            let used = current
                .unwrap_or(0)
                .max(cap.saturating_sub(remaining.unwrap_or(cap)))
                .min(cap);
            MetricValue::Quota {
                used: used.into(),
                limit: cap.into(),
                unit: unit_name.into(),
            }
        }
        _ => MetricValue::Percentage {
            used_pct: used_pct.clamp(0.0, 100.0),
        },
    };
    let mut item = MetricItem::new(
        format!("{id}_{unit}_{n}"),
        label,
        value,
        Presentation::Bar {
            direction: BarDirection::Remaining,
        },
    );
    // Some responses attach the weekly reset to a five-hour plan window.
    let five_hour = id != "mcp" && (unit, n) == (3, 5);
    item.reset_at_ms = raw["nextResetTime"]
        .as_i64()
        .filter(|&t| (1..=253402300799999).contains(&t) && (!five_hour || t <= now + 301 * 60_000));
    Ok(Some(item))
}
