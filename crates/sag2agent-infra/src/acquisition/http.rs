//! HTTPS client with strict host, redirect, DNS, and response-size controls.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_DISPOSITION, CONTENT_TYPE, ETAG, HeaderName, HeaderValue,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED,
};
use reqwest::{Client, Response, StatusCode, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Bounded response metadata and payload.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// HTTP status.
    pub status: StatusCode,
    /// Declared response content type, if provided.
    pub content_type: Option<String>,
    /// Entity tag, if provided.
    pub etag: Option<String>,
    /// Modification time, if provided.
    pub last_modified: Option<String>,
    /// Content disposition, if provided.
    pub content_disposition: Option<String>,
    /// Bounded response bytes. A 304 response has an empty body.
    pub body: Vec<u8>,
}

/// Public HTTPS request failure without request headers or credentials.
#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    /// URL does not match the required HTTPS host policy.
    #[error("URL is not allowed by the HTTPS host policy")]
    InvalidUrl,
    /// Host resolution failed.
    #[error("host resolution failed")]
    Dns,
    /// A resolved address is local, private, reserved, or otherwise non-public.
    #[error("host resolved to a non-public address")]
    NonPublicAddress,
    /// Request or body read failed before receiving a definitive response status.
    #[error("HTTPS request failed")]
    Transport,
    /// Request timed out before receiving a definitive response status.
    #[error("HTTPS request timed out")]
    Timeout,
    /// Server attempted a redirect; redirects are not followed.
    #[error("HTTP redirects are disabled for protected requests")]
    Redirect,
    /// Response status was not successful.
    #[error("remote service returned HTTP {0}")]
    Status(StatusCode),
    /// Response exceeds the caller's byte budget.
    #[error("response exceeded the {limit}-byte limit")]
    TooLarge {
        /// Maximum allowed response length.
        limit: usize,
    },
    /// Conditional request header was invalid.
    #[error("invalid HTTP cache validator")]
    InvalidValidator,
    /// Request construction failed.
    #[error("cannot configure HTTPS request")]
    Client,
}

/// Safe HTTPS GET client for exact, allowlisted hostnames.
#[derive(Debug, Clone, Copy)]
pub struct SafeHttpClient;

impl SafeHttpClient {
    /// Fetch a response from exactly `expected_host`, pinning its validated DNS answers.
    ///
    /// The response body is read incrementally and bounded even when Content-Length is absent.
    /// Redirects are disabled so every request stays on its validated host.
    ///
    /// # Errors
    ///
    /// Returns [`HttpError`] for URL policy violations, non-public DNS answers, transport errors,
    /// redirects, non-success statuses, invalid cache validators, or oversized bodies.
    pub async fn get(
        &self,
        url: &Url,
        expected_host: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        validate_url(url, expected_host)?;
        let host = url.host_str().ok_or(HttpError::InvalidUrl)?;
        let port = url.port_or_known_default().ok_or(HttpError::InvalidUrl)?;
        let client = pinned_client(host, port).await?;
        let response = send_and_read(&client, url, host, etag, last_modified, max_bytes).await?;
        validate_response_status(response.status)?;
        Ok(response)
    }
}

fn validate_response_status(status: StatusCode) -> Result<(), HttpError> {
    // `StatusCode::is_redirection` 覆盖全部 3xx，304 Not Modified 是合法的条件请求响应，
    // 必须在重定向判定之前放行，否则 ETag/Last-Modified 重新验证永远失败。
    if status == StatusCode::NOT_MODIFIED {
        return Ok(());
    }
    if status.is_redirection() {
        return Err(HttpError::Redirect);
    }
    if !status.is_success() {
        return Err(HttpError::Status(status));
    }
    Ok(())
}

async fn pinned_client(host: &str, port: u16) -> Result<Client, HttpError> {
    let lookup = tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((host, port)))
        .await
        .map_err(|_| HttpError::Dns)?;
    let addresses = lookup.map_err(|_| HttpError::Dns)?;
    let addresses = validated_addresses(addresses)?;
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .user_agent("SAG2Agent-MCP/0.1")
        .resolve_to_addrs(host, &addresses)
        .build()
        .map_err(|_| HttpError::Client)
}

async fn send_and_read(
    client: &Client,
    url: &Url,
    host: &str,
    etag: Option<&str>,
    last_modified: Option<&str>,
    max_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    for attempt in 0..=1 {
        let mut request = client.get(url.clone()).header(ACCEPT_ENCODING, "identity");
        if let Some(etag) = etag {
            let value = HeaderValue::from_str(etag).map_err(|_| HttpError::InvalidValidator)?;
            request = request.header(IF_NONE_MATCH, value);
        }
        if let Some(last_modified) = last_modified {
            let value =
                HeaderValue::from_str(last_modified).map_err(|_| HttpError::InvalidValidator)?;
            request = request.header(IF_MODIFIED_SINCE, value);
        }
        tracing::debug!(
            host,
            attempt = attempt + 1,
            "requesting public technical source"
        );
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) if attempt == 0 => {
                let delay = if error.is_timeout() {
                    Duration::ZERO
                } else {
                    MAX_RETRY_DELAY
                };
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                continue;
            }
            Err(error) => {
                return Err(if error.is_timeout() {
                    HttpError::Timeout
                } else {
                    HttpError::Transport
                });
            }
        };
        let status = response.status();
        tracing::debug!(host, %status, "public technical source responded");
        if attempt == 0
            && matches!(
                status,
                StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
        {
            tokio::time::sleep(MAX_RETRY_DELAY).await;
            continue;
        }
        match read_bounded_response(response, max_bytes).await {
            Ok(response) => return Ok(response),
            Err(HttpError::Transport) if attempt == 0 => {
                tokio::time::sleep(MAX_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
    Err(HttpError::Transport)
}

async fn read_bounded_response(
    mut response: Response,
    max_bytes: usize,
) -> Result<HttpResponse, HttpError> {
    let status = response.status();
    let headers = response.headers();
    if status == StatusCode::NOT_MODIFIED {
        return Ok(HttpResponse {
            status,
            content_type: response_header(headers, &CONTENT_TYPE),
            etag: response_header(headers, &ETAG),
            last_modified: response_header(headers, &LAST_MODIFIED),
            content_disposition: response_header(headers, &CONTENT_DISPOSITION),
            body: Vec::new(),
        });
    }
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes_u64)
    {
        return Err(HttpError::TooLarge { limit: max_bytes });
    }
    let content_type = response_header(headers, &CONTENT_TYPE);
    let etag = response_header(headers, &ETAG);
    let last_modified = response_header(headers, &LAST_MODIFIED);
    let content_disposition = response_header(headers, &CONTENT_DISPOSITION);
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| HttpError::Transport)? {
        if body.len().saturating_add(chunk.len()) > max_bytes {
            return Err(HttpError::TooLarge { limit: max_bytes });
        }
        body.extend_from_slice(&chunk);
    }
    tracing::debug!(
        response_bytes = body.len(),
        "read bounded public source response"
    );
    Ok(HttpResponse {
        status,
        content_type,
        etag,
        last_modified,
        content_disposition,
        body,
    })
}

fn response_header(headers: &reqwest::header::HeaderMap, name: &HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Validate a literal IPv4/IPv6 address against conservative public-route policy.
#[must_use]
pub fn is_public_ip(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && (b == 0 || b == 168))
                || (a == 192 && b == 0 && c == 2)
                || (a == 192 && b == 88 && c == 99)
                || (a == 198 && (b == 18 || b == 19))
                || (a == 198 && b == 51 && c == 100)
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(mapped));
            }
            let segments = address.segments();
            !(address.is_unspecified()
                || address.is_loopback()
                || address.is_multicast()
                || (segments[0] & 0xe000) != 0x2000
                || (segments[0] & 0xfe00) == 0xfc00
                || (segments[0] & 0xffc0) == 0xfe80
                || segments[0] == 0x2002
                || (segments[0] == 0x2001 && segments[1] < 0x0200)
                || (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] == 0x3fff && segments[1] & 0xf000 == 0))
        }
    }
}

fn validate_url(url: &Url, expected_host: &str) -> Result<(), HttpError> {
    if url.scheme() != "https"
        || url.host_str() != Some(expected_host)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port().is_some_and(|port| port != 443)
    {
        return Err(HttpError::InvalidUrl);
    }
    Ok(())
}

/// Return a set of socket addresses after enforcing the same global-address policy.
///
/// # Errors
///
/// Returns [`HttpError::Dns`] for an empty address set or [`HttpError::NonPublicAddress`] if any
/// answer is not globally routable.
pub fn validated_addresses(
    addresses: impl IntoIterator<Item = SocketAddr>,
) -> Result<Vec<SocketAddr>, HttpError> {
    let addresses = addresses.into_iter().collect::<Vec<_>>();
    if addresses.is_empty() {
        return Err(HttpError::Dns);
    }
    if addresses.iter().any(|address| !is_public_ip(address.ip())) {
        return Err(HttpError::NonPublicAddress);
    }
    Ok(addresses)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn local_response(response: String) -> Response {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await;
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = client
            .get(format!("http://{address}/"))
            .send()
            .await
            .unwrap();
        server.await.unwrap();
        response
    }

    #[tokio::test]
    async fn rejects_declared_and_chunked_responses_over_the_body_budget() {
        let declared = local_response(
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nabcdef".to_string(),
        )
        .await;
        assert!(matches!(
            read_bounded_response(declared, 5).await,
            Err(HttpError::TooLarge { limit: 5 })
        ));

        let chunked = local_response(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n"
                .to_string(),
        )
        .await;
        assert!(matches!(
            read_bounded_response(chunked, 5).await,
            Err(HttpError::TooLarge { limit: 5 })
        ));
    }

    #[test]
    fn accepts_not_modified_and_rejects_redirects_and_errors() {
        assert!(validate_response_status(StatusCode::NOT_MODIFIED).is_ok());
        assert!(validate_response_status(StatusCode::OK).is_ok());
        for status in [
            StatusCode::MOVED_PERMANENTLY,
            StatusCode::FOUND,
            StatusCode::SEE_OTHER,
            StatusCode::TEMPORARY_REDIRECT,
            StatusCode::PERMANENT_REDIRECT,
        ] {
            assert!(matches!(
                validate_response_status(status),
                Err(HttpError::Redirect)
            ));
        }
        assert!(matches!(
            validate_response_status(StatusCode::NOT_FOUND),
            Err(HttpError::Status(StatusCode::NOT_FOUND))
        ));
    }

    #[tokio::test]
    async fn accepts_not_modified_without_body_and_keeps_validators() {
        let response = local_response(
            "HTTP/1.1 304 Not Modified\r\nETag: \\\"v1\\\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_string(),
        )
        .await;
        let bounded = read_bounded_response(response, 1).await.unwrap();
        assert_eq!(bounded.status, StatusCode::NOT_MODIFIED);
        assert_eq!(bounded.etag.as_deref(), Some("\\\"v1\\\""));
        assert!(bounded.body.is_empty(), "304 must never require a body");
    }

    #[tokio::test]
    async fn never_follows_a_redirect_to_another_host() {
        let metadata_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let redirect_target = format!(
            "http://{}/metadata",
            metadata_listener.local_addr().unwrap()
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {redirect_target}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });
        let url = Url::parse(&format!("http://{address}/start")).unwrap();
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let response = send_and_read(&client, &url, "127.0.0.1", None, None, 1024)
            .await
            .unwrap();
        assert!(matches!(
            validate_response_status(response.status),
            Err(HttpError::Redirect)
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(50), metadata_listener.accept())
                .await
                .is_err(),
            "redirect target must not be contacted"
        );
        server.await.unwrap();
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert!(validate_url(&Url::parse("file:///etc/passwd").unwrap(), "docs.rs").is_err());
        assert!(validate_url(&Url::parse("ftp://docs.rs/file.zip").unwrap(), "docs.rs").is_err());
    }

    #[test]
    fn rejects_non_public_ipv4_and_ipv6_ranges() {
        for address in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
            IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V6("fd00::1".parse().unwrap()),
            IpAddr::V6("fe80::1".parse().unwrap()),
            IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()),
        ] {
            assert!(!is_public_ip(address), "{address} must be blocked");
        }
        assert!(is_public_ip(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(is_public_ip(IpAddr::V6(
            "2606:4700:4700::1111".parse().unwrap()
        )));
    }

    #[test]
    fn requires_https_and_exact_host_without_credentials() {
        let expected = "docs.rs";
        assert!(
            validate_url(
                &Url::parse("https://docs.rs/crate/tokio/1.40.0/download").unwrap(),
                expected
            )
            .is_ok()
        );
        for value in [
            "http://docs.rs/crate/tokio/1.40.0/download",
            "https://docs.rs.evil.example/crate/tokio/1.40.0/download",
            "https://user:pass@docs.rs/crate/tokio/1.40.0/download",
            "https://127.0.0.1/",
        ] {
            assert!(
                validate_url(&Url::parse(value).unwrap(), expected).is_err(),
                "{value}"
            );
        }
    }
}
