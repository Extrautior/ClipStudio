//! HTTP plumbing: clients, redirect policy, retries and rate-limit handling.

use std::io::Read;
use std::thread;
use std::time::Duration;

use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, ETAG, HeaderMap, HeaderValue, IF_NONE_MATCH, USER_AGENT};
use reqwest::{StatusCode, Url};

use crate::error::{Result, UpdateError};
use crate::timeutil;

/// Connect timeout for every request.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Total timeout for metadata (API, manifest, signature) requests.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Idle read timeout while streaming a package.
pub(crate) const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum number of redirects followed.
pub(crate) const MAX_REDIRECTS: usize = 10;

const ALLOWED_HOSTS: [&str; 4] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

fn is_loopback(url: &Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
}

fn is_allowed_host(url: &Url) -> bool {
    match url.host_str() {
        Some(host) => ALLOWED_HOSTS.contains(&host),
        None => false,
    }
}

/// Whether a redirect target may be followed.
///
/// HTTPS is mandatory. The host must be one of GitHub's release/download
/// hosts. With the `test-endpoints` feature, loopback HTTP targets are also
/// accepted; nothing else is.
pub fn redirect_target_allowed(url: &Url) -> bool {
    if url.scheme() == "https" {
        return is_allowed_host(url) || (cfg!(feature = "test-endpoints") && is_loopback(url));
    }
    cfg!(feature = "test-endpoints") && url.scheme() == "http" && is_loopback(url)
}

fn transport_allowed(url: &Url) -> bool {
    url.scheme() == "https" || (cfg!(feature = "test-endpoints") && is_loopback(url))
}

fn redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_REDIRECTS {
            return attempt.error("too many redirects");
        }
        if redirect_target_allowed(attempt.url()) {
            attempt.follow()
        } else {
            attempt.error("redirect target not allowed")
        }
    })
}

/// Client for small metadata requests.
pub(crate) fn metadata_client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(redirect_policy())
        .build()?)
}

/// Client for package downloads: every read may block at most 30 s, which is
/// the read-idle timeout enforced by `reqwest`'s blocking `Read` implementation.
pub(crate) fn download_client() -> Result<Client> {
    Ok(Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(READ_IDLE_TIMEOUT)
        .redirect(redirect_policy())
        .build()?)
}

/// Outcome of a capped GET.
pub(crate) enum FetchOutcome {
    /// HTTP 200 with the body and optional ETag.
    Ok { body: Vec<u8>, etag: Option<String> },
    /// HTTP 304; the cached ETag is returned unchanged.
    NotModified { etag: Option<String> },
    /// HTTP 403/429 with a concrete retry instant (epoch seconds).
    RateLimited { until: i64 },
    /// Any other non-success status.
    Status(u16),
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn header_i64(headers: &HeaderMap, name: &str) -> Option<i64> {
    header_str(headers, name).and_then(|value| value.trim().parse().ok())
}

fn rate_limit_until(headers: &HeaderMap, now: i64) -> Option<i64> {
    if let Some(seconds) = header_i64(headers, "retry-after") {
        return Some(now + seconds.max(0));
    }
    let exhausted = header_str(headers, "x-ratelimit-remaining")
        .map(|value| value.trim() == "0")
        .unwrap_or(false);
    if exhausted && let Some(reset) = header_i64(headers, "x-ratelimit-reset") {
        return Some(reset.max(now));
    }
    None
}

pub(crate) fn retry_backoff(attempt: u32) -> Duration {
    let base_ms: u64 = if cfg!(feature = "test-endpoints") {
        1
    } else {
        500
    };
    Duration::from_millis(base_ms << attempt.min(8))
}

fn read_capped(response: Response, cap: u64) -> Result<Vec<u8>> {
    if let Some(length) = response.content_length()
        && length > cap
    {
        return Err(UpdateError::oversize(format!(
            "response advertises {length} bytes, cap is {cap}"
        )));
    }
    let mut body = Vec::new();
    response.take(cap + 1).read_to_end(&mut body)?;
    if body.len() as u64 > cap {
        return Err(UpdateError::oversize(format!(
            "response exceeded the {cap} byte cap"
        )));
    }
    Ok(body)
}

/// GET `url` with size cap, conditional ETag, up to `retries` retries with
/// exponential backoff, and rate-limit interpretation.
pub(crate) fn get_with_retries(
    client: &Client,
    url: &str,
    user_agent: &str,
    etag: Option<&str>,
    cap: u64,
    retries: u32,
) -> Result<FetchOutcome> {
    let parsed = Url::parse(url)
        .map_err(|error| UpdateError::config(format!("invalid URL {url:?}: {error}")))?;
    if !transport_allowed(&parsed) {
        return Err(UpdateError::config(
            "refusing non-HTTPS update endpoint".to_owned(),
        ));
    }

    let mut headers = HeaderMap::new();
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_str(user_agent)
            .map_err(|error| UpdateError::config(format!("invalid user agent: {error}")))?,
    );
    if let Some(tag) = etag {
        headers.insert(
            IF_NONE_MATCH,
            HeaderValue::from_str(tag)
                .map_err(|error| UpdateError::config(format!("invalid ETag: {error}")))?,
        );
    }

    let mut attempt = 0_u32;
    loop {
        let response = match client.get(url).headers(headers.clone()).send() {
            Ok(response) => response,
            Err(error) => {
                if attempt < retries {
                    thread::sleep(retry_backoff(attempt));
                    attempt += 1;
                    continue;
                }
                return Err(error.into());
            }
        };

        let status = response.status();
        let response_headers = response.headers().clone();
        let response_etag = header_str(&response_headers, ETAG.as_str());

        if status == StatusCode::NOT_MODIFIED {
            return Ok(FetchOutcome::NotModified {
                etag: response_etag,
            });
        }
        if status == StatusCode::OK {
            let body = read_capped(response, cap)?;
            return Ok(FetchOutcome::Ok {
                body,
                etag: response_etag,
            });
        }
        if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
            let now = timeutil::now_epoch();
            if let Some(until) = rate_limit_until(&response_headers, now) {
                return Ok(FetchOutcome::RateLimited { until });
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                return Ok(FetchOutcome::RateLimited { until: now + 3600 });
            }
        }
        if status.is_server_error() && attempt < retries {
            thread::sleep(retry_backoff(attempt));
            attempt += 1;
            continue;
        }
        return Ok(FetchOutcome::Status(status.as_u16()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).expect("valid url")
    }

    #[test]
    fn allows_https_github_hosts() {
        for host in ALLOWED_HOSTS {
            assert!(redirect_target_allowed(&url(&format!(
                "https://{host}/some/path"
            ))));
        }
    }

    #[test]
    fn rejects_http_and_foreign_hosts() {
        assert!(!redirect_target_allowed(&url("http://github.com/x")));
        assert!(!redirect_target_allowed(&url("https://example.com/x")));
        assert!(!redirect_target_allowed(&url(
            "https://objects.githubusercontent.com.evil.example/x"
        )));
        assert_eq!(
            redirect_target_allowed(&url("https://127.0.0.1/x")),
            cfg!(feature = "test-endpoints")
        );
    }

    #[test]
    fn loopback_only_with_test_endpoints() {
        let loopback = url("http://127.0.0.1:8080/tag/asset");
        assert_eq!(
            redirect_target_allowed(&loopback),
            cfg!(feature = "test-endpoints")
        );
        let localhost = url("http://localhost:9/x");
        assert_eq!(
            redirect_target_allowed(&localhost),
            cfg!(feature = "test-endpoints")
        );
    }

    #[test]
    fn transport_rejects_plain_http_to_public_hosts() {
        let http = url("http://github.com/x");
        assert!(!transport_allowed(&http));
        assert!(transport_allowed(&url("https://github.com/x")));
        assert_eq!(
            transport_allowed(&url("http://127.0.0.1:8080/x")),
            cfg!(feature = "test-endpoints")
        );
    }
}
