use crate::{ProviderError::*, Result};
use async_trait::async_trait;
use reqwest::{Client, NoProxy, Proxy, StatusCode, redirect::Policy};
use serde_json::Value;
use std::time::Duration;

pub enum ProxyMode<'a> {
    Inherit,
    Direct,
    Custom(&'a str),
}

#[async_trait]
pub trait Http: Send + Sync {
    async fn get(&self, url: &str) -> Result<Value>;
}

/// Scoped to one account and one refresh. Never mutate process-wide proxy variables.
pub struct HttpClient<'a> {
    client: Client,
    api_key: &'a str,
}

impl<'a> HttpClient<'a> {
    pub fn new(mode: ProxyMode<'_>, api_key: &'a str) -> Result<Self> {
        let builder = Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15));
        let builder = match mode {
            ProxyMode::Inherit => builder,
            ProxyMode::Direct => builder.no_proxy(),
            ProxyMode::Custom(url) => {
                let proxy = Proxy::all(url)
                    .map_err(|_| InvalidConfig("Invalid proxy URL."))?
                    .no_proxy(NoProxy::from_string("localhost,127.0.0.1,::1"));
                builder.no_proxy().proxy(proxy)
            }
        };
        Ok(Self {
            client: builder.build().map_err(|_| Network)?,
            api_key,
        })
    }
}

#[async_trait]
impl Http for HttpClient<'_> {
    async fn get(&self, url: &str) -> Result<Value> {
        let mut response = self
            .client
            .get(url)
            .header("Accept", "application/json")
            .bearer_auth(self.api_key)
            .send()
            .await
            .map_err(|_| Network)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(Unauthorized),
            StatusCode::PRECONDITION_FAILED => return Err(PreconditionFailed),
            StatusCode::TOO_MANY_REQUESTS => return Err(RateLimited),
            _ => return Err(Unavailable),
        }
        let mut body = Vec::new();
        while let Some(bytes) = response.chunk().await.map_err(|_| Network)? {
            if body.len() + bytes.len() > 4 * 1024 * 1024 {
                return Err(InvalidResponse);
            }
            body.extend_from_slice(&bytes);
        }
        serde_json::from_slice(&body).map_err(|_| InvalidResponse)
    }
}
