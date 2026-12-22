//! Quota of a ChatGPT login the app holds itself.

use std::sync::Arc;

use saddler_core::ProviderError;

use super::client::Authorize;
use crate::ClientInfo;
use crate::usage::read::detached;
use crate::usage::wham::{Wham, client_headers};
use crate::usage::{Quota, UsageProbe};

struct ChatGptUsage {
    auth: Arc<dyn Authorize>,
    client: ClientInfo,
    wham: Wham,
}

/// Reads the quota of the ChatGPT account `auth` signs in, the one behind
/// [`CompatibleHarness::with_chatgpt`](super::CompatibleHarness::with_chatgpt).
/// `auth` runs after the headers that name `client`, once per fetch and again
/// when ChatGPT refuses its token; its error is the fetch's.
pub fn chatgpt_usage_probe(auth: Arc<dyn Authorize>, client: ClientInfo) -> Arc<dyn UsageProbe> {
    Arc::new(ChatGptUsage {
        auth,
        client,
        wham: Wham::default(),
    })
}

#[async_trait::async_trait]
impl UsageProbe for ChatGptUsage {
    async fn fetch(&self) -> Result<Quota, ProviderError> {
        let mut headers = client_headers(&self.client)?;
        let auth = self.auth.clone();
        let mut headers =
            detached(async move { auth.authorize(&mut headers).await.map(|()| headers) }).await??;
        let mut answer = self.wham.usage(&headers).await?;
        if answer.0 == 401 {
            let (auth, mut next) = (self.auth.clone(), headers.clone());
            let renewed = detached(async move {
                let renewed = auth.reauthorize(&mut next).await?;
                Ok::<_, ProviderError>(renewed.then_some(next))
            });
            if let Some(next) = renewed.await?? {
                headers = next;
                answer = self.wham.usage(&headers).await?;
            }
        }
        self.wham.quota(headers, answer).await
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderMap;
    use saddler_core::ErrorKind;

    use super::*;
    use crate::usage::testserver::serve;

    struct Login(Result<&'static str, &'static str>);

    #[async_trait::async_trait]
    impl Authorize for Login {
        async fn authorize(&self, h: &mut HeaderMap) -> Result<(), ProviderError> {
            let bearer = self.0.map_err(|e| ProviderError::new(ErrorKind::Auth, e))?;
            h.insert("Authorization", bearer.parse().unwrap());
            h.insert("ChatGPT-Account-Id", "ws".parse().unwrap());
            Ok(())
        }

        async fn reauthorize(&self, h: &mut HeaderMap) -> Result<bool, ProviderError> {
            let stale = h["Authorization"] == "Bearer stale";
            h.insert("Authorization", "Bearer fresh".parse().unwrap());
            Ok(stale)
        }
    }

    fn probe(base: String, login: Login) -> ChatGptUsage {
        ChatGptUsage {
            auth: Arc::new(login),
            client: ClientInfo::default(),
            wham: Wham {
                base,
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn reads_the_authorized_account() {
        const USAGE: &str =
            r#"{"plan_type":"plus","rate_limit":{"primary_window":{"used_percent":5}}}"#;
        for (status, body, kind) in [
            (200, USAGE, None),
            (401, "", Some(ErrorKind::Auth)),
            (429, "", Some(ErrorKind::Transient)),
        ] {
            let (base, seen) = serve(move |_| (status, body)).await;
            let got = probe(base, Login(Ok("Bearer tb"))).fetch().await;
            assert_eq!(got.as_ref().err().map(|e| e.kind), kind, "{status}");
            if let Ok(q) = got {
                assert_eq!((q.plan.as_deref(), q.windows.len()), (Some("Plus"), 1));
            }
            let seen = seen.lock();
            assert_eq!(seen[0].header("authorization"), "Bearer tb");
            assert_eq!(seen[0].header("chatgpt-account-id"), "ws");
            assert_eq!(seen[0].header("originator"), "saddler");
        }
    }

    #[tokio::test]
    async fn a_refused_token_is_replaced_once() {
        let (base, seen) = serve(|r| match r.header("authorization") {
            "Bearer fresh" => (
                200,
                r#"{"rate_limit":{"primary_window":{"used_percent":5}}}"#,
            ),
            _ => (401, ""),
        })
        .await;
        let q = probe(base, Login(Ok("Bearer stale"))).fetch().await;
        assert_eq!(q.unwrap().windows.len(), 1);
        assert_eq!(seen.lock().len(), 2);
    }

    #[tokio::test]
    async fn a_refused_login_sends_nothing() {
        let (base, seen) = serve(|_| (200, "{}")).await;
        let e = probe(base, Login(Err("signed out")))
            .fetch()
            .await
            .unwrap_err();
        assert_eq!(
            (e.kind, e.message.as_str()),
            (ErrorKind::Auth, "signed out")
        );
        assert!(seen.lock().is_empty());
    }
}
