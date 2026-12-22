//! Logins for agents that run in a sandbox.
//!
//! The CLI in the sandbox signs in with stand-ins ([`RemoteAuth::stand_ins`])
//! that hold no real token. The app's own proxy takes its requests, admits
//! the ones [`RemoteAuth::routes`] names, and swaps the stand-in for the real
//! [`Credential`], which never enters the sandbox. The proxy and the sandbox
//! are the app's.
//!
//! Stand-ins are easy to guess and prove nothing: the proxy must only be
//! reachable from the app's sandboxes.

#[cfg(any(feature = "codex", feature = "chatgpt"))]
pub(crate) mod chatgpt;

use std::borrow::Cow;

use saddler_core::{ErrorKind, ProviderError};

/// A request the proxy may take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The HTTP method, in capitals.
    pub method: &'static str,
    /// The host, reached over `https` on port 443.
    pub host: Cow<'static, str>,
    /// The exact path, or everything below it when it ends in `/*`.
    pub path: Cow<'static, str>,
    /// What the proxy does with the request.
    pub via: Via,
}

/// What the proxy does with a request of a [`Route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Via {
    /// Forward it with [`Credential::headers`], once its bearer is
    /// [`Credential::stand_in`].
    Signed,
    /// Forward it as it is: it is public.
    Open,
    /// Answer it with this JSON, once its bearer is
    /// [`Credential::stand_in`]. Never forward it.
    Answer(&'static str),
}

impl Route {
    pub(crate) const fn new(
        method: &'static str,
        host: &'static str,
        path: &'static str,
        via: Via,
    ) -> Self {
        Self {
            method,
            host: Cow::Borrowed(host),
            path: Cow::Borrowed(path),
            via,
        }
    }

    pub(crate) const fn signed(
        method: &'static str,
        host: &'static str,
        path: &'static str,
    ) -> Self {
        Self::new(method, host, path, Via::Signed)
    }

    /// Whether a request is this route's. `path` comes without its query and
    /// as the client sent it: below a `/*`, one that a server could resolve to
    /// somewhere else (`..`, an escape, a backslash) is refused.
    pub fn takes(&self, method: &str, host: &str, path: &str) -> bool {
        let plain = |rest: &str| {
            !rest.contains("..")
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"/-._~:@".contains(&b))
        };
        let path_fits = match self.path.strip_suffix('*') {
            Some(prefix) => path.strip_prefix(prefix).is_some_and(plain),
            None => self.path == path,
        };
        self.method == method && self.host == host && path_fits
    }
}

/// What signs one forwarded request. `Debug` leaves the values out.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential {
    /// Set on the request (names in lower case) after its own
    /// `authorization` is dropped.
    pub headers: Vec<(String, String)>,
    /// The bearer the sandbox's request must carry; refuse any other.
    pub stand_in: String,
}

impl Credential {
    pub(crate) fn bearer(token: &str, stand_in: &str) -> Self {
        Self {
            headers: vec![("authorization".into(), format!("Bearer {token}"))],
            stand_in: stand_in.into(),
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self.headers.iter().map(|(k, _)| k).collect();
        f.debug_struct("Credential")
            .field("headers", &names)
            .finish_non_exhaustive()
    }
}

/// What signs the CLI in inside the sandbox. Holds no secret; it may hold the
/// account id and plan, which the CLI needs to pick its models.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandIns {
    /// Files to write.
    pub files: Vec<StandInFile>,
    /// Environment variables to set.
    pub env: Vec<(String, String)>,
}

/// One file of [`StandIns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandInFile {
    /// Where it goes, relative to the sandbox's home.
    pub path: String,
    /// What it holds.
    pub content: Vec<u8>,
}

/// One login, lent to the app's proxy. Providers return it from their
/// `remote_auth` method.
#[async_trait::async_trait]
pub trait RemoteAuth: Send + Sync {
    /// Every request the proxy may take; refuse all others.
    fn routes(&self) -> Vec<Route>;

    /// What signs in the sandbox's CLI as this machine's login.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when this machine is not signed in,
    /// [`ErrorKind::Unavailable`] when the provider is set up without a login
    /// to lend.
    async fn stand_ins(&self) -> Result<StandIns, ProviderError>;

    /// What signs a request of `route`, one of [`RemoteAuth::routes`], right
    /// now. A login near its expiry is refreshed first. `stale` is the
    /// credential the host just refused (401), so it is refreshed too, unless
    /// another request already did.
    ///
    /// # Errors
    ///
    /// [`ErrorKind::Auth`] when this machine is not signed in or there is
    /// nothing newer than `stale`, [`ErrorKind::Unavailable`] when the
    /// provider is set up without a login to lend, [`ErrorKind::Failed`] when
    /// `route` takes no credential of this login.
    async fn credential(
        &self,
        route: &Route,
        stale: Option<&Credential>,
    ) -> Result<Credential, ProviderError>;
}

/// ChatGPT's model request.
#[cfg(any(feature = "codex", feature = "acp", feature = "chatgpt"))]
pub(crate) const CHATGPT_RESPONSES: Route =
    Route::signed("POST", "chatgpt.com", "/backend-api/codex/responses");

/// Refuses a route that is not in `routes`, so a credential goes only where
/// this login lends it.
pub(crate) fn admit(routes: &[Route], route: &Route) -> Result<(), ProviderError> {
    if route.via != Via::Open && routes.contains(route) {
        return Ok(());
    }
    Err(ProviderError::failed(format!(
        "no credential for {} {}{}",
        route.method, route.host, route.path
    )))
}

/// `cred`, unless it is the one the host just refused.
pub(crate) fn unless_refused(
    cred: Credential,
    stale: Option<&Credential>,
    hint: &str,
) -> Result<Credential, ProviderError> {
    if stale == Some(&cred) {
        return Err(auth_error(format!("the login was refused: {hint}")));
    }
    Ok(cred)
}

pub(crate) fn auth_error(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ErrorKind::Auth, message)
}

/// Runs `work` to its end even when the request that needs it is dropped: a
/// refresh cut short can lose a single-use refresh token.
pub(crate) async fn to_end<T: Send + 'static>(
    work: impl Future<Output = Result<T, ProviderError>> + Send + 'static,
) -> Result<T, ProviderError> {
    tokio::spawn(work)
        .await
        .unwrap_or_else(|e| Err(ProviderError::failed(e.to_string())))
}

/// Runs a CLI that refreshes its own login, in its own store, as it starts.
#[cfg(any(feature = "claude", feature = "acp"))]
pub(crate) async fn run_refresh(label: &str, mut cmd: tokio::process::Command) {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(std::time::Duration::from_secs(60), cmd.status()).await {
        Ok(Ok(s)) if s.success() => {}
        Ok(Ok(s)) => tracing::warn!("{label}: refreshing the login: {s}"),
        Ok(Err(e)) => tracing::warn!("{label}: refreshing the login: {e}"),
        Err(_) => tracing::warn!("{label}: refreshing the login timed out"),
    }
}

/// The macOS keychain item of `service`; `None` without one, and elsewhere.
#[cfg(any(feature = "claude", feature = "acp"))]
pub(crate) async fn keychain(
    service: &str,
    account: Option<&str>,
) -> Result<Option<Vec<u8>>, ProviderError> {
    // Unit tests must not read the developer's own logins.
    if cfg!(test) || !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let mut cmd = tokio::process::Command::new("/usr/bin/security");
    cmd.args(["find-generic-password", "-s", service])
        .args(account.into_iter().flat_map(|a| ["-a", a]))
        .arg("-w")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output()).await {
        Ok(Ok(out)) => Ok(out.status.success().then_some(out.stdout)),
        Ok(Err(e)) => Err(ProviderError::failed(format!("read the keychain: {e}"))),
        Err(_) => Err(ProviderError::failed("read the keychain: timed out")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Everything logged on this thread while the guard lives.
    #[cfg(any(feature = "claude", feature = "codex", feature = "acp"))]
    #[derive(Clone, Default)]
    pub(crate) struct Logs(std::sync::Arc<parking_lot::Mutex<String>>);

    #[cfg(any(feature = "claude", feature = "codex", feature = "acp"))]
    impl Logs {
        pub(crate) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
            let logs = Self::default();
            let guard = tracing::subscriber::set_default(logs.clone());
            (logs, guard)
        }

        pub(crate) fn text(&self) -> String {
            self.0.lock().clone()
        }
    }

    #[cfg(any(feature = "claude", feature = "codex", feature = "acp"))]
    impl tracing::Subscriber for Logs {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut out = self.0.lock();
            event.record(&mut |f: &tracing::field::Field, v: &dyn std::fmt::Debug| {
                out.push_str(&format!("{f}={v:?}\n"));
            });
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Writes an executable script through a short-lived `/bin/sh`, so no thread
    /// of the test process holds it open when another one spawns (`ETXTBSY`).
    #[cfg(any(feature = "claude", feature = "acp"))]
    pub(crate) fn write_script(path: &std::path::Path, body: &str) {
        let ok = std::process::Command::new("/bin/sh")
            .args(["-c", r#"printf '%s' "$2" > "$1" && chmod +x "$1""#, "sh"])
            .arg(path)
            .arg(body)
            .status();
        assert!(ok.unwrap().success());
    }

    #[test]
    fn a_credential_does_not_print() {
        let c = Credential::bearer("real-secret", "stand-in");
        let text = format!("{c:?}");
        assert!(text.contains("authorization"), "{text}");
        assert!(!text.contains("real-secret"), "{text}");
    }

    #[test]
    fn a_route_takes_its_path_or_what_is_below_a_star() {
        let exact = Route::signed("POST", "h", "/v1/messages");
        assert!(exact.takes("POST", "h", "/v1/messages"));
        for (method, host, path) in [
            ("GET", "h", "/v1/messages"),
            ("POST", "g", "/v1/messages"),
            ("POST", "h.evil", "/v1/messages"),
            ("POST", "h", "/v1/messages/x"),
            ("POST", "h", "/v1/messages/../x"),
            ("POST", "h", "/v1"),
        ] {
            assert!(!exact.takes(method, host, path), "{method} {host}{path}");
        }
        let below = Route::signed("POST", "h", "/zen/v1/*");
        assert!(below.takes("POST", "h", "/zen/v1/responses"));
        assert!(below.takes(
            "POST",
            "h",
            "/zen/v1/models/gemini-3.5:streamGenerateContent"
        ));
        for path in [
            "/zen/v2/responses",
            "/zen/v1",
            "/zen/v1/../../account",
            "/zen/v1/%2e%2e/account",
            "/zen/v1/..\\account",
            "/zen/v1/.\t./account",
            "/zen/v1/x%2f..",
        ] {
            assert!(!below.takes("POST", "h", path), "{path}");
        }
    }

    #[test]
    fn a_credential_is_only_for_an_admitted_route() {
        let routes = [
            Route::signed("POST", "h", "/a"),
            Route::new("GET", "h", "/open", Via::Open),
        ];
        assert!(admit(&routes, &routes[0]).is_ok());
        for r in [&routes[1], &Route::signed("POST", "evil", "/a")] {
            assert_eq!(admit(&routes, r).unwrap_err().kind, ErrorKind::Failed);
        }
    }
}
