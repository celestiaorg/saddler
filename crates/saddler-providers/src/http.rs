//! The reqwest client the HTTP-speaking providers share.

/// A client that never panics: platforms without a CA store fall back to an
/// empty root store, so plain HTTP (local servers) still works and HTTPS
/// fails with a certificate error.
pub(crate) fn client(
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> reqwest::Client {
    configure(reqwest::Client::builder())
        .build()
        .unwrap_or_else(|_| {
            configure(reqwest::Client::builder().tls_certs_only([]))
                .build()
                .expect("a client with an empty root store builds")
        })
}
