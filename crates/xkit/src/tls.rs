//! Trusting Apple's certificate authorities.
//!
//! Apple's auth servers are certified by Apple itself: `gsa.apple.com` — sign-in
//! and provisioning alike — chains to the original Apple Root CA, a SHA-1
//! certificate no Linux trust store ships, and rustls refuses SHA-1 signatures
//! outright ("we don't have (or want) SHA1"). So requests to Grand Slam go
//! through the system OpenSSL, which verifies that chain the way curl does, with
//! Apple's public roots added to its trust store. The Swift reference bundles
//! the same certificates on Linux (`AsyncHTTPClient+HTTP.swift`). Everything
//! else — the CDN downloads, the developer-portal APIs — chains to roots rustls
//! already trusts and stays on rustls.
//!
//! <https://www.apple.com/certificateauthority/>

use reqwest::ClientBuilder;

use crate::{Error, Result};

/// Apple's public roots: the PEMs Apple publishes, as the reference bundles them.
const ROOTS: [(&str, &str); 3] = [
    (
        "Apple Root CA",
        include_str!("../assets/apple/apple-root-ca.pem"),
    ),
    (
        "Apple Root CA - G2",
        include_str!("../assets/apple/apple-root-ca-g2.pem"),
    ),
    (
        "Apple Root CA - G3",
        include_str!("../assets/apple/apple-root-ca-g3.pem"),
    ),
];

/// A client builder for Apple's auth services: system OpenSSL plus Apple's
/// roots, so the SHA-1 chain `gsa.apple.com` serves verifies. The roots go in
/// through OpenSSL's own connector — reqwest's `add_root_certificate` only
/// reaches rustls, so an OpenSSL client built that way never sees them.
/// `gsa.apple.com` answers 404 for its API over HTTP/2, so this stays on
/// HTTP/1.1, which is what the reference's Linux client negotiates for it.
pub(crate) fn apple() -> Result<ClientBuilder> {
    let mut tls = native_tls::TlsConnector::builder();
    for (name, pem) in ROOTS {
        for cert in native_tls::Certificate::stack_from_pem(pem.as_bytes()).map_err(|e| {
            Error::msg(format!(
                "the bundled certificate for {name} is unusable: {e}"
            ))
        })? {
            tls.add_root_certificate(cert);
        }
    }
    let connector = tls
        .build()
        .map_err(|e| Error::msg(format!("cannot build Apple's trust store: {e}")))?;
    Ok(ClientBuilder::new()
        .tls_backend_preconfigured(connector)
        .connect_timeout(std::time::Duration::from_secs(15))
        .timeout(std::time::Duration::from_secs(60))
        .http1_only())
}
