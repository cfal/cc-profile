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
                    api_key("Use a Moonshot API key for the selected region."),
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
        let body = ctx.http.get(url).await?;
        if body["code"] != 0 || body["status"] != true {
            return Err(ProviderError::Unavailable);
        }
        let data = &body["data"];
        let mut snapshot = ProviderSnapshot::default();
        for (id, label, presentation) in [
            ("available_balance", "Available balance", Presentation::Hero),
            ("cash_balance", "Cash", Presentation::Row),
            ("voucher_balance", "Vouchers", Presentation::Row),
        ] {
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
