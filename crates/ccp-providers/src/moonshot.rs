use crate::{
    registry::{api_key, decimal},
    *,
};

pub struct Moonshot;

#[async_trait]
impl Provider for Moonshot {
    fn descriptor(&self) -> &'static ProviderDescriptor {
        const {
            &ProviderDescriptor {
                id: "moonshot",
                name: "Moonshot AI",
                website: "https://www.moonshot.ai/",
                dashboard_url: None,
                fields: &[
                    api_key(
                        "Use an Open Platform key for prepaid balances. For subscription quotas, choose Kimi Code.",
                    ),
                    ConfigField {
                        key: "region",
                        label: "Region",
                        kind: FieldType::Select(&[
                            ("global", "International (USD)"),
                            ("cn", "China (CNY)"),
                        ]),
                        required: true,
                        hint: "",
                    },
                ],
            }
        }
    }

    async fn fetch(&self, ctx: &FetchContext<'_>) -> Result<ProviderSnapshot> {
        let (url, currency) = match ctx.config.get("region").map(String::as_str) {
            Some("global") => ("https://api.moonshot.ai/v1/users/me/balance", "USD"),
            Some("cn") => ("https://api.moonshot.cn/v1/users/me/balance", "CNY"),
            _ => return Err(ProviderError::InvalidConfig("Select a Moonshot region.")),
        };
        let body = match ctx.http.get(url).await {
            Err(ProviderError::Unauthorized) => {
                return Err(ProviderError::Account(
                    "Check your Moonshot Open Platform key and region. For a China subscription, add Kimi Code in Providers.",
                ));
            }
            result => result?,
        };
        if (body["code"] != 0 && body["code"] != "0") || body["status"] != true {
            return Err(ProviderError::Unavailable);
        }
        let data = &body["data"];
        let mut snapshot = ProviderSnapshot::default();
        for (id, label, presentation) in [
            ("available_balance", "Available balance", Presentation::Hero),
            ("cash_balance", "Cash", Presentation::Row),
            ("voucher_balance", "Vouchers", Presentation::Row),
        ] {
            if id != "available_balance" && data[id].is_null() {
                continue;
            }
            snapshot.items.push(MetricItem::money(
                id,
                label,
                decimal(&data[id])?,
                currency,
                presentation,
            ));
        }
        Ok(snapshot)
    }
}
