//! Client ID Metadata Documents: an HTTPS `client_id` names a JSON document the
//! client hosts. It is fetched once per hour at most, from public addresses
//! only, without redirects, and capped at 64 KiB.
use serde_json::Value;
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::time::Duration;

pub(crate) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

const MAX_DOCUMENT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) trait ClientMetadata: Send + Sync {
    /// The parsed document, or a fixed reason.
    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Value, &'static str>>;
}

/// Addresses a metadata fetch may reach: globally routable unicast only.
pub(crate) fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0)
                || (a == 198 && (18..20).contains(&b))
                || a >= 240)
        }
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            // Require ordinary global unicast. Exclude special allocations
            // inside 2000::/3, including 6to4 and both documentation ranges.
            (first & 0xe000) == 0x2000
                && !(first == 0x2001 && (second <= 0x01ff || second == 0x0db8))
                && first != 0x2002
                && !(first == 0x3fff && second < 0x1000)
        }
    }
}

/// Fetches over HTTPS from a resolved, checked public address pinned for the
/// connection, so a second resolution cannot redirect it.
pub(crate) struct PublicFetch;

impl ClientMetadata for PublicFetch {
    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Value, &'static str>> {
        Box::pin(async move {
            let parsed = reqwest::Url::parse(url).map_err(|_| "client_metadata_url")?;
            let host = parsed.host_str().ok_or("client_metadata_url")?.to_owned();
            if parsed.scheme() != "https" || parsed.username() != "" || parsed.password().is_some()
            {
                return Err("client_metadata_url");
            }
            let port = parsed.port_or_known_default().unwrap_or(443);
            let addresses: Vec<_> =
                tokio::time::timeout(TIMEOUT, tokio::net::lookup_host((host.as_str(), port)))
                    .await
                    .map_err(|_| "client_metadata_unavailable")?
                    .map_err(|_| "client_metadata_unavailable")?
                    .collect();
            if addresses.is_empty() || !addresses.iter().all(|a| public_address(a.ip())) {
                return Err("client_metadata_address");
            }
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(TIMEOUT)
                .https_only(true)
                .no_proxy()
                .resolve(&host, addresses[0])
                .build()
                .map_err(|_| "client_metadata_unavailable")?;
            let mut response = client
                .get(parsed)
                .header(reqwest::header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|_| "client_metadata_unavailable")?;
            if response.status() != reqwest::StatusCode::OK {
                return Err("client_metadata_unavailable");
            }
            let mut body = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "client_metadata_unavailable")?
            {
                if body.len() + chunk.len() > MAX_DOCUMENT {
                    return Err("client_metadata_too_large");
                }
                body.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&body).map_err(|_| "client_metadata_invalid")
        })
    }
}
