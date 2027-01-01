//! The HTTP client of the tests.

/// reqwest is built without a TLS provider, and panics if none is installed.
pub fn builder() -> reqwest::ClientBuilder {
    // Deprecated for its lack of post-quantum algorithms, but the operator uses ring as well.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    // Fails if another test was first, with the same provider.
    let _ = provider.install_default();
    reqwest::Client::builder()
}
