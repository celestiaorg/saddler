//! An endpoint's key and headers, lent to an app's proxy.

use std::sync::Arc;

use reqwest::header::CONTENT_TYPE;
use saddler_core::ProviderError;

use super::{Client, CompatibleHarness};
use crate::remote_auth::{Credential, RemoteAuth, Route, StandIns, Via, admit, unless_refused};

/// The [`CompatibleProvider::api_key`](super::CompatibleProvider::api_key) an
/// endpoint gets in the sandbox, where its `extra_headers` stay empty: the
/// proxy sets the real ones.
pub fn stand_in_key(id: &str) -> String {
    format!("sk-saddler-standin-{id}")
}

pub(super) struct Login(pub Arc<CompatibleHarness>);

impl Login {
    fn client(&self) -> Client {
        self.0.client_for(&self.0.config())
    }
}

/// The requests the harness makes; none unless the endpoint is `https` on its
/// default port. The ChatGPT route's login is the app's.
fn routes(client: &Client) -> Vec<Route> {
    if client.chatgpt {
        return Vec::new();
    }
    let route = |method, url: String| {
        let url = reqwest::Url::parse(&url).ok()?;
        if url.scheme() != "https" || url.port().is_some() {
            return None;
        }
        Some(Route {
            method,
            host: url.host_str()?.to_owned().into(),
            path: url.path().to_owned().into(),
            via: Via::Signed,
        })
    };
    let models = format!("{}/models", client.api_root());
    [route("POST", client.endpoint()), route("GET", models)]
        .into_iter()
        .flatten()
        .collect()
}

#[async_trait::async_trait]
impl RemoteAuth for Login {
    fn routes(&self) -> Vec<Route> {
        routes(&self.client())
    }

    async fn stand_ins(&self) -> Result<StandIns, ProviderError> {
        Ok(StandIns::default())
    }

    async fn credential(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError> {
        let client = self.client();
        admit(&routes(&client), route)?;
        let mut headers = client
            .headers()
            .await
            .map_err(|e| ProviderError::failed(e.to_string()))?;
        headers.remove(CONTENT_TYPE);
        let headers = headers
            .iter()
            .map(|(k, v)| {
                let v = String::from_utf8_lossy(v.as_bytes()).into_owned();
                (k.as_str().to_owned(), v)
            })
            .collect();
        let cred = Credential {
            headers,
            stand_in: stand_in_key(&self.0.id),
        };
        unless_refused(cred, stale, "check the endpoint's API key")
    }
}

#[cfg(test)]
mod tests {
    use saddler_core::ErrorKind;

    use super::*;
    use crate::compatible::{CompatibleApi, CompatibleConfig, CompatibleProvider};

    fn harness(base_url: &str) -> Arc<CompatibleHarness> {
        Arc::new(CompatibleHarness::new(CompatibleConfig {
            provider: CompatibleProvider {
                id: "router".into(),
                base_url: base_url.into(),
                api_key: "sk-real".into(),
                extra_headers: [("X-Title".to_owned(), "App".to_owned())].into(),
                api: CompatibleApi::ChatCompletions,
                ..Default::default()
            },
            ..Default::default()
        }))
    }

    #[tokio::test]
    async fn an_https_endpoint_is_signed_with_its_key_and_headers() {
        let h = harness("https://openrouter.ai/api/v1/");
        let l = h.remote_auth();
        let routes = l.routes();
        let list: Vec<_> = routes
            .iter()
            .map(|r| format!("{} {}{}", r.method, r.host, r.path))
            .collect();
        assert_eq!(
            list,
            [
                "POST openrouter.ai/api/v1/chat/completions",
                "GET openrouter.ai/api/v1/models",
            ]
        );
        let mut c = l.credential(&routes[0], None).await.unwrap();
        c.headers.sort();
        assert_eq!(
            c.headers,
            [
                ("authorization".to_owned(), "Bearer sk-real".to_owned()),
                ("x-title".to_owned(), "App".to_owned()),
            ]
        );
        assert_eq!(c.stand_in, "sk-saddler-standin-router");
        assert_eq!(l.stand_ins().await.unwrap(), StandIns::default());

        let c = l.credential(&routes[0], None).await.unwrap();
        let e = l.credential(&routes[0], Some(&c)).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Auth, "a refused key has no successor");
        assert!(!format!("{e:?}").contains("sk-real"));
    }

    #[tokio::test]
    async fn a_new_endpoints_key_never_signs_the_old_ones_route() {
        let h = harness("https://old.example");
        let l = h.remote_auth();
        let old = l.routes()[0].clone();
        assert_eq!(old.path, "/v1/chat/completions");
        h.reconfigure(CompatibleConfig {
            provider: CompatibleProvider {
                base_url: "https://new.example".into(),
                api_key: "sk-real-new".into(),
                ..Default::default()
            },
            ..Default::default()
        });
        let e = l.credential(&old, None).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Failed);
        assert_eq!(l.routes()[0].host, "new.example");
    }

    #[test]
    fn a_plain_or_odd_endpoint_has_no_route() {
        for url in [
            "http://127.0.0.1:11434/v1",
            "https://h.example:8443/v1",
            "nonsense",
            "",
        ] {
            assert!(harness(url).remote_auth().routes().is_empty(), "{url}");
        }
    }
}
