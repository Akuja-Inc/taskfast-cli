// SPDX-License-Identifier: MIT
//! Testnet faucet client. Wraps the public Tempo moderato faucet at
//! `POST https://tempo.com/developers/api/faucet`, which returns `{"data": [{tx...}]}`
//! with one entry per token dispensed (gas token + USDC).
//!
//! **Dev / staging only.** Production agents never hit a faucet — the
//! owning human funds the wallet manually at <https://wallet.tempo.xyz>
//! before the agent posts or settles. Callers must gate on network
//! before calling in; this module does not self-gate because it has no
//! network context of its own.
//!
//! Scope is narrow on purpose — we POST, parse enough to surface tx hashes
//! to the caller, and return. Balance polling is the caller's concern.

use serde::Deserialize;

pub const TEMPO_TESTNET_FAUCET_URL: &str = "https://tempo.com/developers/api/faucet";

#[derive(Debug, thiserror::Error)]
pub enum FaucetError {
    #[error("faucet http request failed: {0}")]
    Http(#[source] reqwest::Error),
    #[error("faucet returned status {status}: {body}")]
    Status { status: u16, body: String },
    #[error("faucet response missing data array")]
    MalformedResponse,
}

/// Error of [`request_testnet_funds_from`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FaucetFromError {
    #[error("faucet http client could not be built: {0}")]
    Client(#[source] taskfast_client::Error),
    #[error("faucet response is larger than {MAX_FAUCET_BODY_BYTES} bytes")]
    ResponseTooLarge,
    #[error("faucet response is not valid JSON: {0}")]
    Decode(#[source] serde_json::Error),
    #[error(transparent)]
    Faucet(#[from] FaucetError),
}

const MAX_FAUCET_BODY_BYTES: usize = 64 * 1024;

async fn read_up_to_cap(mut resp: reqwest::Response) -> Result<(Vec<u8>, bool), reqwest::Error> {
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        let room = MAX_FAUCET_BODY_BYTES - body.len();
        if chunk.len() > room {
            body.extend_from_slice(&chunk[..room]);
            return Ok((body, true));
        }
        body.extend_from_slice(&chunk);
    }
    Ok((body, false))
}

impl From<reqwest::Error> for FaucetError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e.without_url())
    }
}

#[derive(Debug, Deserialize)]
struct FaucetResponse {
    #[serde(default)]
    data: Option<Vec<FaucetEntry>>,
}

#[derive(Debug, Deserialize)]
struct FaucetEntry {
    /// The faucet emits `{"hash": "0x..."}` per drop. Kept as a bare
    /// `hash` here to match the server; aliased in case the schema ever
    /// grows a `tx_hash` synonym without breaking us.
    #[serde(default, alias = "tx_hash")]
    hash: Option<String>,
    #[serde(default)]
    token: Option<String>,
}

/// Summary of one faucet dispense — what token was dropped and the
/// broadcast tx hash, if the faucet surfaced one.
#[derive(Debug, Clone)]
pub struct FaucetDrop {
    pub token: Option<String>,
    pub tx_hash: Option<String>,
}

/// POST to the Tempo moderato faucet for `address` and return a summary
/// per dispensed token. The faucet response shape varies (gas token +
/// USDC come back as separate entries), so we keep the return loose.
///
/// Pass [`taskfast_client::keyless_http_client`]. A 3xx status is reported as
/// an error, but a client that follows redirects has already followed it, and
/// an authenticated TaskFast client would send its `X-API-Key` to Tempo.
pub async fn request_testnet_funds(
    http: &reqwest::Client,
    address: &str,
) -> Result<Vec<FaucetDrop>, FaucetError> {
    request_testnet_funds_at(http, TEMPO_TESTNET_FAUCET_URL, address).await
}

/// [`request_testnet_funds`] against a caller-chosen faucet `url`, with the
/// shared keyless client (timeouts, no redirects, no `X-API-Key`) and response
/// bodies capped at 64 KiB.
pub async fn request_testnet_funds_from(
    url: &str,
    address: &str,
) -> Result<Vec<FaucetDrop>, FaucetFromError> {
    let http = taskfast_client::keyless_http_client().map_err(FaucetFromError::Client)?;
    let resp = post(&http, url, address).await?;
    let status = resp.status();
    let (bytes, exceeded) = read_up_to_cap(resp).await.map_err(FaucetError::from)?;
    if !status.is_success() {
        return Err(FaucetError::Status {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
        .into());
    }
    if exceeded {
        return Err(FaucetFromError::ResponseTooLarge);
    }
    let parsed: FaucetResponse = serde_json::from_slice(&bytes).map_err(FaucetFromError::Decode)?;
    Ok(into_drops(parsed)?)
}

async fn post(
    http: &reqwest::Client,
    url: &str,
    address: &str,
) -> Result<reqwest::Response, FaucetError> {
    let resp = http
        .post(url)
        .json(&serde_json::json!({ "address": address }))
        .send()
        .await?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(FaucetError::Status {
            status: status.as_u16(),
            body: String::new(),
        });
    }
    Ok(resp)
}

fn into_drops(parsed: FaucetResponse) -> Result<Vec<FaucetDrop>, FaucetError> {
    let entries = parsed.data.ok_or(FaucetError::MalformedResponse)?;
    Ok(entries
        .into_iter()
        .map(|e| FaucetDrop {
            token: e.token,
            tx_hash: e.hash,
        })
        .collect())
}

async fn request_testnet_funds_at(
    http: &reqwest::Client,
    url: &str,
    address: &str,
) -> Result<Vec<FaucetDrop>, FaucetError> {
    let resp = post(http, url, address).await?;
    let status = resp.status();
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        return Err(FaucetError::Status {
            status: status.as_u16(),
            body,
        });
    }
    let parsed: FaucetResponse = resp.json().await?;
    into_drops(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_redirect_from_the_faucet_is_a_failure_with_its_status() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let faucet = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(308).insert_header("location", "/moved"))
            .mount(&faucet)
            .await;
        let http = taskfast_client::keyless_http_client().unwrap();

        let err = request_testnet_funds_at(&http, &faucet.uri(), "0xabc")
            .await
            .expect_err("a 3xx is not a success");

        assert!(
            matches!(err, FaucetError::Status { status: 308, .. }),
            "{err:?}"
        );
        assert!(err.to_string().contains("308"));
        assert_eq!(faucet.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_redirect_with_a_stalled_body_fails_at_once_without_body_text() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut tcp, _) = listener.accept().unwrap();
            let mut buf = [0u8; 8192];
            let _ = tcp.read(&mut buf);
            tcp.write_all(
                b"HTTP/1.1 308 Permanent Redirect\r\nLocation: /moved\r\nContent-Length: 100\r\n\r\nbody-secret-token",
            )
            .unwrap();
            std::thread::sleep(std::time::Duration::from_secs(15));
        });
        let http = taskfast_client::keyless_http_client().unwrap();

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            request_testnet_funds_at(&http, &url, "0xabc"),
        )
        .await
        .expect("faucet waited for the redirect body")
        .expect_err("a 3xx is not a success");

        assert!(
            matches!(err, FaucetError::Status { status: 308, .. }),
            "{err:?}"
        );
        assert!(!err.to_string().contains("body-secret-token"));
    }

    async fn drive<F: std::future::Future>(fut: F) -> F::Output {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                out = &mut fut => return out,
                () = async {
                    tokio::time::advance(std::time::Duration::from_millis(10)).await;
                    tokio::task::yield_now().await;
                } => {}
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_success_body_times_out_as_a_decode_error() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut tcp, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = tcp.read(&mut buf).await;
            tcp.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{")
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });

        let err = tokio::time::timeout(
            std::time::Duration::from_mins(2),
            drive(request_testnet_funds_from(&url, "0xabc")),
        )
        .await
        .expect("the client deadline fires before the outer guard")
        .expect_err("a stalled body is a failure");

        let FaucetFromError::Faucet(FaucetError::Http(cause)) = err else {
            panic!("{err:?}");
        };
        assert!(cause.is_timeout() && cause.is_decode(), "{cause:?}");
    }

    #[tokio::test]
    async fn a_success_under_the_cap_returns_the_drops_for_the_posted_address() {
        use wiremock::matchers::{body_json, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let faucet = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(serde_json::json!({ "address": "0xabc" })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": [{ "token": "USDC", "hash": "0xfeed" }]
            })))
            .expect(1)
            .mount(&faucet)
            .await;

        let drops = request_testnet_funds_from(&faucet.uri(), "0xabc")
            .await
            .expect("an ordinary response succeeds");

        assert_eq!(drops.len(), 1);
        assert_eq!(drops[0].token.as_deref(), Some("USDC"));
        assert_eq!(drops[0].tx_hash.as_deref(), Some("0xfeed"));
    }

    #[tokio::test]
    async fn the_legacy_function_still_reports_a_bad_data_shape_as_a_decode_error() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let faucet = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "data": {} })),
            )
            .mount(&faucet)
            .await;
        let http = taskfast_client::keyless_http_client().unwrap();

        let err = request_testnet_funds_at(&http, &faucet.uri(), "0xabc")
            .await
            .expect_err("data is not an array");

        assert!(
            matches!(&err, FaucetError::Http(e) if e.is_decode()),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn an_oversized_success_body_is_refused() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let faucet = MockServer::start().await;
        let body = format!("{{\"data\":[],\"pad\":\"{}\"}}", "a".repeat(1024 * 1024));
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&faucet)
            .await;

        let err = request_testnet_funds_from(&faucet.uri(), "0xabc")
            .await
            .expect_err("an oversized body is refused");

        assert!(matches!(err, FaucetFromError::ResponseTooLarge), "{err:?}");
    }

    #[tokio::test]
    async fn an_oversized_error_body_is_truncated() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let faucet = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("e".repeat(1024 * 1024)))
            .mount(&faucet)
            .await;

        let err = request_testnet_funds_from(&faucet.uri(), "0xabc")
            .await
            .expect_err("500 is a failure");

        match err {
            FaucetFromError::Faucet(FaucetError::Status { status: 500, body }) => {
                assert_eq!(body.len(), 64 * 1024);
            }
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn http_error_keeps_its_source_without_the_url() {
        let held = tokio::net::TcpSocket::new_v4().unwrap();
        held.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = held.local_addr().unwrap().port();
        let e = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}/dummy-route-token"))
            .send()
            .await
            .expect_err("nothing is listening");
        assert!(e.url().is_some(), "fixture must carry a url");

        let err = FaucetError::from(e);

        let source = std::error::Error::source(&err).expect("source kept");
        let kept = source
            .downcast_ref::<reqwest::Error>()
            .expect("reqwest error");
        assert!(kept.url().is_none());
        assert!(!err.to_string().contains("dummy-route-token"), "{err}");
    }
}
