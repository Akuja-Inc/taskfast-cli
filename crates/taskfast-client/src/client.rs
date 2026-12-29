// SPDX-License-Identifier: MIT
//! Authenticated TaskFast client.
//!
//! [`TaskFastClient`] wraps the progenitor-generated [`crate::api::Client`]
//! with the cross-cutting concerns the generated code deliberately omits:
//!
//!   1. **Auth** — injects `X-API-Key` on every request via reqwest's
//!      `default_headers`, so every generated method call carries it without
//!      per-call plumbing.
//!   2. **Typed errors** — translates [`crate::api::Error<()>`] into
//!      [`crate::errors::Error`] by reading the response body of an
//!      `UnexpectedResponse` and classifying by status code. The normalizer
//!      strips non-2xx response declarations from the spec (see
//!      `taskfast_codegen::normalize_spec`), so every TaskFast failure arrives as
//!      `UnexpectedResponse` — we are the single funnel.
//!
//! Callers invoke generated endpoints through [`TaskFastClient::call`], for example
//! `client.call(|c| c.get_agent_profile()).await`, which unwraps the body and maps
//! the error. [`TaskFastClient::call_ok`] does the same for a read whose error is
//! ignored, without waiting for the error body.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use progenitor_client::ClientInfo;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;

use crate::api;
use crate::errors::{Error, Result};
use crate::retry::{parse_retry_after, Retry, Step};

/// Default connect timeout for the underlying reqwest::Client.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Default total request timeout (connect + body read).
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap on any single response body we read (16 MiB). TaskFast
/// responses are JSON envelopes — the largest realistic payload is a
/// task list page, ~KBs. A 16-MiB ceiling gives generous headroom
/// while preventing a compromised (or buggy) server from memory-
/// exhausting the CLI with a gigabyte body.
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Per-request timeout for upload complete: the server waits on its ingest
/// Worker hashing the whole object, which can outlast the default 30s.
const COMPLETE_REQUEST_TIMEOUT: Duration = Duration::from_mins(5);
/// Total time allowed for one streamed file download.
const DOWNLOAD_REQUEST_TIMEOUT: Duration = Duration::from_mins(10);
/// Upload complete: 500 ms doubling to 10 s, bounded by the ticket expiry and
/// by [`COMPLETE_BUDGET`]. It ignores `Retry-After` and does not retry a 429.
pub(crate) const COMPLETE_RETRY: Retry = Retry {
    base: Duration::from_millis(500),
    cap: Duration::from_secs(10),
    max_retries: None,
    max_hint: Duration::from_secs(10),
};

/// Total time one upload complete may spend, sends and waits together, from
/// the first send. Well under the 600 s a worker hand-in is allowed.
const COMPLETE_BUDGET: Duration = Duration::from_mins(4);

const COMPLETE_GRACE: jiff::SignedDuration = jiff::SignedDuration::from_mins(15);

fn build_http(headers: HeaderMap) -> Result<reqwest::Client> {
    Ok(reqwest::ClientBuilder::new()
        .default_headers(headers)
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .timeout(DEFAULT_REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// A reqwest client with no default headers, for third-party hosts that must
/// never see `X-API-Key` (the testnet faucet). Same connect and total timeouts
/// and the same refusal of redirects as [`TaskFastClient::from_api_key`].
pub fn keyless_http_client() -> Result<reqwest::Client> {
    build_http(HeaderMap::new())
}

/// Authenticated TaskFast API client.
pub struct TaskFastClient {
    inner: api::Client,
    /// Per-client cache of the public `GET /config/network` payload.
    /// Fetched lazily on first access; immutable per deployment, so a
    /// process-lifetime cache is sufficient.
    network_cfg: OnceCell<NetworkConfigResponse>,
}

#[doc = "One validated check in a refused completion evaluation. Text is not sanitized for display."]
pub struct CompletionCheck {
    #[doc = "Whether the check passed."]
    pub passed: bool,
    #[doc = "Human-readable criterion description."]
    pub description: String,
    #[doc = "Server check type."]
    pub check_type: String,
    #[doc = "Expected value for the check."]
    pub expected_value: String,
    #[doc = "Evidence reported by the server."]
    pub evidence: String,
    #[doc = "Server explanation, if present."]
    pub error: Option<String>,
}

impl TaskFastClient {
    /// Construct a client from an API key. The key is sent as `X-API-Key`
    /// on every request; the underlying reqwest::Client marks the header
    /// sensitive so it won't appear in debug traces.
    ///
    /// `base_url` is the API host (e.g. `https://api.taskfast.app`). The
    /// generated client appends the unprefixed path keys from the spec.
    /// Callers pass hosts, not versioned paths; a trailing `/` is tolerated.
    pub fn from_api_key(base_url: &str, api_key: &str) -> Result<Self> {
        let mut value = HeaderValue::from_str(api_key)
            .map_err(|_| Error::Auth("api key contains invalid header bytes".into()))?;
        value.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert("X-API-Key", value);
        Self::with_default_headers(base_url, headers)
    }

    /// Construct a client that sends no `X-API-Key`, for the public
    /// routes a caller has no credential for: [`Self::create_unclaimed_agent`]
    /// and [`Self::get_asyncapi_raw`]. Same timeouts and redirect policy
    /// as [`Self::from_api_key`]; an authenticated call through it fails
    /// server-side with 401, which is the correct outcome.
    pub fn anonymous(base_url: &str) -> Result<Self> {
        Self::with_default_headers(base_url, HeaderMap::new())
    }

    fn with_default_headers(base_url: &str, headers: HeaderMap) -> Result<Self> {
        let http = build_http(headers)?;

        let resolved = base_url.trim_end_matches('/').to_owned();

        Ok(Self {
            inner: api::Client::new_with_client(&resolved, http),
            network_cfg: OnceCell::new(),
        })
    }

    /// Underlying reqwest::Client, pre-configured with the `X-API-Key` header.
    /// Use it only for the deployment's own `/rpc/{network}` proxy URL: the
    /// key is sent to whatever host a request built from it names.
    pub fn http_client(&self) -> reqwest::Client {
        self.inner.client().clone()
    }

    /// The base URL this client sends to, without a trailing `/`.
    pub fn base_url(&self) -> &str {
        self.inner.baseurl()
    }

    /// `POST /new` — create an unclaimed poster agent with no login
    /// (gh#238, server taskfast#1617). Returns the agent's key together with
    /// the `claim_url` a person opens later to take it over, and the
    /// `expires_at` after which that key stops working.
    ///
    /// Public: build the client with [`Self::anonymous`]. Sent exactly once
    /// and never retried — the server counts
    /// every request against a per-address daily limit, refused ones
    /// included, so a retry would spend the caller's quota for nothing.
    ///
    /// The server's three documented refusals are expected results of a
    /// keyless init rather than faults, so they come back as
    /// [`NewAgentOutcome`] variants, decided here on the raw response where
    /// the status and the JSON envelope are still available. 429 and 503
    /// count as those refusals only when the body is the server's
    /// `{error, message}` envelope; an edge or load balancer answering
    /// instead is the generic [`Error`], like any other call. Every other
    /// non-2xx (422 for a bad name, 401, …) is the generic [`Error`] too.
    pub async fn create_unclaimed_agent(
        &self,
        body: &api::types::NewAgentRequest,
    ) -> Result<NewAgentOutcome> {
        match self.inner.create_unclaimed_agent(body).await {
            Ok(resp) => Ok(NewAgentOutcome::Created(Box::new(resp.into_inner()))),
            Err(api::Error::UnexpectedResponse(resp)) => classify_new_agent_response(resp).await,
            Err(e) => Err(map_api_error(e).await),
        }
    }

    /// `GET /users/me` — fetch the human owner's display name + email.
    ///
    /// Hand-rolled because the endpoint is not yet in `spec/openapi.yaml`
    /// (server-side work in flight). 404 is promoted to `Ok(None)` so
    /// callers can gracefully fall back when running against an older
    /// server deployment; every other non-2xx is surfaced via the shared
    /// `classify_response` funnel.
    pub async fn get_user_profile(&self) -> Result<Option<UserProfile>> {
        let url = format!("{}/users/me", self.inner.baseurl());
        let resp = self.send(self.inner.client().get(url)).await?;
        let status = resp.status();
        if status.is_success() {
            let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
            return Ok(Some(serde_json::from_slice::<UserProfile>(&bytes)?));
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        Err(classify_response(resp).await)
    }

    /// Upload a file artifact to `POST /tasks/{task_id}/artifacts`.
    ///
    /// Hand-rolled because progenitor's default templates skip `multipart/
    /// form-data` endpoints. We reuse the inner reqwest::Client (same auth
    /// headers, same timeouts) and funnel non-2xx responses through the
    /// same `classify_response` used for generated methods — so upload
    /// errors map to the same `Error` variants as every other call.
    pub async fn upload_artifact(
        &self,
        task_id: &uuid::Uuid,
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    ) -> Result<api::types::Artifact> {
        self.upload_multipart(
            UploadTarget::Artifact,
            task_id,
            filename,
            content_type,
            bytes,
        )
        .await
    }

    /// Multipart form upload to `POST /tasks/{task_id}/{target}`, decoded as `T`.
    pub async fn upload_multipart<T: serde::de::DeserializeOwned>(
        &self,
        target: UploadTarget,
        task_id: &uuid::Uuid,
        filename: String,
        content_type: String,
        bytes: Vec<u8>,
    ) -> Result<T> {
        let url = format!(
            "{}/tasks/{}/{}",
            self.inner.baseurl(),
            task_id,
            target.segment()
        );
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename)
            .mime_str(&content_type)
            .map_err(|e| Error::Server(format!("invalid content-type: {e}")))?;
        let form = reqwest::multipart::Form::new().part("file", part);
        let resp = self
            .send(self.inner.client().post(url).multipart(form))
            .await?;
        if resp.status().is_success() {
            let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
            Ok(serde_json::from_slice::<T>(&bytes)?)
        } else {
            Err(classify_response(resp).await)
        }
    }

    /// `POST /tasks/{task_id}/artifacts/uploads` — ask for a direct-upload
    /// ticket (gh#193). The server checks `size_bytes` against its own
    /// per-type cap here, before any bytes move, so oversize files fail as
    /// 413 `file_too_large` carrying `max_bytes`. The CLI holds no cap.
    ///
    /// Hand-rolled until the endpoint lands in `spec/openapi.yaml`
    /// (taskfast#1690). 404 is promoted to `Ok(None)`: an older server with
    /// no direct-upload endpoint.
    pub async fn initiate_artifact_upload(
        &self,
        task_id: &uuid::Uuid,
        filename: &str,
        content_type: &str,
        size_bytes: u64,
    ) -> Result<Option<ArtifactUpload>> {
        self.initiate_upload(
            UploadTarget::Artifact,
            task_id,
            filename,
            content_type,
            size_bytes,
        )
        .await
    }

    /// Direct-upload ticket for `target`: `POST /tasks/{task_id}/{target}/uploads`.
    pub async fn initiate_upload(
        &self,
        target: UploadTarget,
        task_id: &uuid::Uuid,
        filename: &str,
        content_type: &str,
        size_bytes: u64,
    ) -> Result<Option<ArtifactUpload>> {
        let url = format!(
            "{}/tasks/{}/{}/uploads",
            self.inner.baseurl(),
            task_id,
            target.segment()
        );
        let body = serde_json::json!({
            "filename": filename,
            "content_type": content_type,
            "size_bytes": size_bytes,
        });
        let resp = self.send(self.inner.client().post(url).json(&body)).await?;
        let status = resp.status();
        if status.is_success() {
            let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
            return Ok(Some(serde_json::from_slice::<ArtifactUpload>(&bytes)?));
        }
        if status == reqwest::StatusCode::NOT_FOUND && target != UploadTarget::BidSample {
            return Ok(None);
        }
        Err(classify_response(resp).await)
    }

    /// `POST /tasks/{task_id}/artifacts/uploads/{upload_id}/complete` — have
    /// the server fingerprint the PUT object and record the artifact.
    ///
    /// Complete is idempotent server-side, so 503 (ingest Worker unreachable)
    /// and transport failures (including our own timeout while the Worker
    /// hashes a large file) retry with doubling backoff until `expires_at`.
    /// Only complete retries; the caller must never PUT again.
    pub async fn complete_artifact_upload(
        &self,
        task_id: &uuid::Uuid,
        upload_id: &uuid::Uuid,
        expires_at: jiff::Timestamp,
    ) -> Result<api::types::Artifact> {
        self.complete_upload(UploadTarget::Artifact, task_id, upload_id, expires_at)
            .await
    }

    /// Complete a direct upload for `target`, decoded as `T`; retries as
    /// [`Self::complete_artifact_upload`] does.
    pub async fn complete_upload<T: serde::de::DeserializeOwned>(
        &self,
        target: UploadTarget,
        task_id: &uuid::Uuid,
        upload_id: &uuid::Uuid,
        expires_at: jiff::Timestamp,
    ) -> Result<T> {
        let url = format!(
            "{}/tasks/{}/{}/uploads/{}/complete",
            self.inner.baseurl(),
            task_id,
            target.segment(),
            upload_id
        );
        let expires_at = match target {
            UploadTarget::BidSample => expires_at
                .checked_add(COMPLETE_GRACE)
                .map_err(|_| Error::Server("upload ticket expiry is out of range".into()))?,
            _ => expires_at,
        };
        let remaining = jiff::Timestamp::now()
            .duration_until(expires_at)
            .max(jiff::SignedDuration::ZERO)
            .unsigned_abs();
        let budget_end = tokio::time::Instant::now() + COMPLETE_BUDGET;
        let deadline = (tokio::time::Instant::now() + remaining).min(budget_end);
        COMPLETE_RETRY
            .run_noting(
                Some(deadline),
                || jiff::Timestamp::now() >= expires_at,
                |err: &Error, retry, delay| {
                    tracing::warn!(
                        ?delay,
                        retry,
                        error = err.kind(),
                        "retrying after transient error"
                    );
                },
                |_| async {
                    let sent = self
                        .send(
                            self.inner.client().post(&url).timeout(
                                COMPLETE_REQUEST_TIMEOUT.min(
                                    budget_end
                                        .saturating_duration_since(tokio::time::Instant::now())
                                        .max(Duration::from_secs(1)),
                                ),
                            ),
                        )
                        .await;
                    match sent {
                        Ok(resp) if resp.status().is_success() => {
                            match read_body_capped(resp, MAX_RESPONSE_BYTES).await {
                                Ok(bytes) => {
                                    Step::Done(serde_json::from_slice(&bytes).map_err(Error::from))
                                }
                                Err(err @ Error::Network(_)) => Step::Retry { err, hint: None },
                                Err(err) => Step::Done(Err(err)),
                            }
                        }
                        Ok(resp) if resp.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                            Step::Retry {
                                err: classify_response(resp).await,
                                hint: None,
                            }
                        }
                        Ok(resp) => Step::Done(Err(classify_response(resp).await)),
                        Err(err) => Step::Retry { err, hint: None },
                    }
                },
            )
            .await
    }

    /// `GET /tasks/{task_id}/input_files/{file_id}/download` as a live
    /// response, so the caller streams the body in chunks: the 16 MiB
    /// response cap does not apply to file bytes. A non-2xx answer is
    /// classified like every other call.
    pub async fn download_task_input_file(
        &self,
        task_id: &uuid::Uuid,
        file_id: &uuid::Uuid,
    ) -> Result<reqwest::Response> {
        self.download_stream(&format!("tasks/{task_id}/input_files/{file_id}/download"))
            .await
    }

    /// `GET /bid_samples/{sample_id}/download`, streamed like
    /// [`Self::download_task_input_file`].
    pub async fn download_bid_sample(&self, sample_id: &uuid::Uuid) -> Result<reqwest::Response> {
        self.download_stream(&format!("bid_samples/{sample_id}/download"))
            .await
    }

    /// `GET /tasks/{task_id}/artifacts/{artifact_id}/download`, streamed like
    /// [`Self::download_task_input_file`]. The server states the body's
    /// keccak-256 in the `x-content-keccak256` response header.
    pub async fn download_artifact(
        &self,
        task_id: &uuid::Uuid,
        artifact_id: &uuid::Uuid,
    ) -> Result<reqwest::Response> {
        self.download_stream(&format!("tasks/{task_id}/artifacts/{artifact_id}/download"))
            .await
    }

    async fn download_stream(&self, path: &str) -> Result<reqwest::Response> {
        let url = format!("{}/{}", self.inner.baseurl(), path);
        let resp = self
            .send(
                self.inner
                    .client()
                    .get(url)
                    .timeout(DOWNLOAD_REQUEST_TIMEOUT),
            )
            .await?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(classify_response(resp).await)
        }
    }

    /// `GET /config/network` — per-network chain metadata.
    ///
    /// Public endpoint, no auth required; the `X-API-Key` header attached by
    /// `from_api_key` is harmless on the server side. Result is cached on
    /// this client instance for the rest of the process — the payload is
    /// immutable per deployment (operator-side config changes require a
    /// redeploy to take effect).
    ///
    /// Each entry's `rpc_url` points at this same deployment's authenticated
    /// `POST /rpc/{network}` proxy, NOT the upstream Tempo gateway.
    pub async fn fetch_network_config(&self) -> Result<&NetworkConfigResponse> {
        self.network_cfg
            .get_or_try_init(|| async {
                let url = format!("{}/config/network", self.inner.baseurl());
                let resp = self.send(self.inner.client().get(url)).await?;
                if !resp.status().is_success() {
                    return Err(classify_response(resp).await);
                }
                let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
                Ok(serde_json::from_slice::<NetworkConfigResponse>(&bytes)?)
            })
            .await
    }

    #[doc = "Set a task's bid order once. Returns `None` on HTTP 404 without retrying."]
    pub async fn set_task_bid_order(
        &self,
        task_id: &uuid::Uuid,
        body: &api::types::TaskBidOrderRequest,
    ) -> Result<Option<api::types::TaskDetail>> {
        match self.inner.set_task_bid_order(task_id, body).await {
            Ok(resp) => Ok(Some(resp.into_inner())),
            Err(api::Error::UnexpectedResponse(resp))
                if resp.status() == reqwest::StatusCode::NOT_FOUND =>
            {
                Ok(None)
            }
            Err(err) => Err(map_api_error(err).await),
        }
    }

    #[doc = "List a task's bids with preformatted query values, without rounding decimal filters."]
    #[doc = "Sends one request and decodes the generated `TaskBidListResponse` type."]
    pub async fn list_task_bids_exact(
        &self,
        task_id: &uuid::Uuid,
        query: &[(&str, String)],
    ) -> Result<api::types::TaskBidListResponse> {
        let url = format!("{}/tasks/{task_id}/bids", self.inner.baseurl());
        let req = self
            .inner
            .client()
            .get(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header("api-version", api::Client::api_version());
        let resp = self.send(req.query(query)).await?;
        if resp.status() != reqwest::StatusCode::OK {
            return Err(classify_response(resp).await);
        }
        let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
        let page: api::types::TaskBidListResponse = serde_json::from_slice(&bytes)?;
        #[derive(Deserialize)]
        struct HoldMeta {
            #[serde(default, rename = "bids_held_back")]
            _held: bool,
        }
        #[derive(Deserialize)]
        struct HoldPage {
            #[serde(rename = "meta")]
            _meta: Option<HoldMeta>,
        }
        if page
            .meta
            .as_ref()
            .is_some_and(|meta| meta.bids_held_back.is_none())
        {
            serde_json::from_slice::<HoldPage>(&bytes)?;
        }
        Ok(page)
    }

    /// `GET /agents/me` — raw JSON escape hatch.
    ///
    /// Mirrors the generated `get_agent_profile` but returns the body as
    /// [`serde_json::Value`] so `taskfast me` can print fields the server
    /// added after this client's spec was vendored (gh#172).
    pub async fn get_agent_profile_raw(&self) -> Result<serde_json::Value> {
        let url = format!("{}/agents/me", self.inner.baseurl());
        let resp = self.send(self.inner.client().get(url)).await?;
        if !resp.status().is_success() {
            return Err(classify_response(resp).await);
        }
        let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
        Ok(serde_json::from_slice::<serde_json::Value>(&bytes)?)
    }

    #[doc = "`GET /bids/{bid_id}/escrow/quote`: the escrow terms that accepting"]
    #[doc = "one pending bid would fund, for its poster only. Sent once, never"]
    #[doc = "cached. A body that is not a JSON object, names another bid, lacks a"]
    #[doc = "term, or carries a malformed address or an amount that is not a string"]
    #[doc = "of ASCII digits is [`Error::Decode`]."]
    pub async fn escrow_quote(&self, bid_id: &uuid::Uuid) -> Result<EscrowQuote> {
        let url = format!("{}/bids/{bid_id}/escrow/quote", self.inner.baseurl());
        let resp = self.send(self.inner.client().get(url)).await?;
        if !resp.status().is_success() {
            return Err(classify_response(resp).await);
        }
        let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
        if !bytes.trim_ascii_start().starts_with(b"{") {
            return Err(Error::Decode(serde::de::Error::custom(
                "escrow quote is not a JSON object",
            )));
        }
        let quote: EscrowQuote = serde_json::from_slice(&bytes)?;
        if quote.bid_id != *bid_id {
            return Err(Error::Decode(serde::de::Error::custom(
                "escrow quote names another bid",
            )));
        }
        Ok(quote)
    }

    /// `GET /asyncapi.json` — the public AsyncAPI event spec, as raw JSON.
    ///
    /// Builds its own [`Self::anonymous`] client for `base_url`, so no
    /// `X-API-Key` is ever sent. A non-2xx answer is [`Error::Server`] carrying only the status: the body
    /// is never read, so a stalled error body cannot hold the call.
    pub async fn get_asyncapi_raw(base_url: &str) -> Result<serde_json::Value> {
        let client = Self::anonymous(base_url)?;
        let url = format!("{}/asyncapi.json", client.inner.baseurl());
        let resp = client.send(client.inner.client().get(url)).await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(Error::Server(format!(
                "GET /asyncapi.json → HTTP {}",
                status.as_u16()
            )));
        }
        let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
        Ok(serde_json::from_slice::<serde_json::Value>(&bytes)?)
    }

    /// Run one generated call once: unwrap its body, or map its error to [`Error`].
    pub async fn call<'a, T, F, Fut>(&'a self, op: F) -> Result<T>
    where
        F: FnOnce(&'a api::Client) -> Fut,
        Fut: Future<
            Output = std::result::Result<progenitor_client::ResponseValue<T>, api::Error<()>>,
        >,
    {
        match op(&self.inner).await {
            Ok(v) => Ok(v.into_inner()),
            Err(e) => Err(map_api_error(e).await),
        }
    }

    /// `POST /task_drafts/{draft_id}/submit`, like [`Self::call`], but a
    /// failure also carries the HTTP status (`None` when no reply arrived) and
    /// the server's `Retry-After` in seconds. A 429 reports
    /// that wait as `retry_after`.
    ///
    /// # Errors
    /// The same [`Error`] as [`Self::call`], with the status and named wait.
    pub async fn submit_task_draft_keeping_wait(
        &self,
        draft_id: &uuid::Uuid,
        body: &api::types::TaskDraftSubmitRequest,
    ) -> std::result::Result<
        api::types::TaskDraftSubmitResponse,
        (Error, Option<u16>, Option<Duration>),
    > {
        match self.inner.submit_task_draft(draft_id, body).await {
            Ok(v) => Ok(v.into_inner()),
            Err(api::Error::UnexpectedResponse(resp)) => {
                let status = resp.status().as_u16();
                let wait = parse_retry_after(resp.headers());
                let mut err = classify_response(resp).await;
                if let (Error::RateLimited { retry_after }, Some(wait)) = (&mut err, wait) {
                    *retry_after = wait;
                }
                Err((err, Some(status), wait))
            }
            Err(e) => Err((map_api_error(e).await, None, None)),
        }
    }

    #[doc = "Submit completion once. On failure, return the original error and whether the completion check refused this task's delivery."]
    pub async fn submit_completion_with_refusal(
        &self,
        task_id: &uuid::Uuid,
        body: &api::types::CompletionSubmission,
    ) -> std::result::Result<api::types::CompletionSuccess, (Error, bool)> {
        self.submit_completion_with_checks(task_id, body)
            .await
            .map_err(|(err, checks)| (err, checks.is_some()))
    }

    #[doc = "Submit completion once. On failure, return the original error and the checks of a confirmed refusal, if any. A confirmed refusal can have an empty check list."]
    pub async fn submit_completion_with_checks(
        &self,
        task_id: &uuid::Uuid,
        body: &api::types::CompletionSubmission,
    ) -> std::result::Result<api::types::CompletionSuccess, (Error, Option<Vec<CompletionCheck>>)>
    {
        match self.inner.submit_completion(task_id, body).await {
            Ok(value) => Ok(value.into_inner()),
            Err(api::Error::UnexpectedResponse(resp))
                if resp.status() == reqwest::StatusCode::UNPROCESSABLE_ENTITY =>
            {
                let status = resp.status();
                let retry_after = parse_retry_after(resp.headers());
                let bytes = read_error_bytes(resp).await;
                let checks = completion_refusal_results(&bytes, task_id).map(|results| {
                    results
                        .into_iter()
                        .map(|result| CompletionCheck {
                            passed: result.passed,
                            description: result.criterion.description,
                            check_type: result.criterion.check_type,
                            expected_value: result.criterion.expected_value,
                            evidence: result.evidence,
                            error: result.error,
                        })
                        .collect()
                });
                Err((
                    classify_status(status, retry_after, &String::from_utf8_lossy(&bytes)),
                    checks,
                ))
            }
            Err(err) => Err((map_api_error(err).await, None)),
        }
    }

    /// [`Self::call`] for a read whose error is ignored: `None` on failure, error body never read.
    pub async fn call_ok<'a, T, F, Fut>(&'a self, op: F) -> Option<T>
    where
        F: FnOnce(&'a api::Client) -> Fut,
        Fut: Future<
            Output = std::result::Result<progenitor_client::ResponseValue<T>, api::Error<()>>,
        >,
    {
        op(&self.inner)
            .await
            .ok()
            .map(progenitor_client::ResponseValue::into_inner)
    }

    /// `GET /agents/me` once: `Ok(None)` on 404 without reading the body.
    pub async fn probe_profile(&self) -> Result<Option<api::types::AgentProfile>> {
        match self.inner.get_agent_profile().await {
            Ok(v) => Ok(Some(v.into_inner())),
            Err(api::Error::UnexpectedResponse(r))
                if r.status() == reqwest::StatusCode::NOT_FOUND =>
            {
                Ok(None)
            }
            Err(e) => Err(map_api_error(e).await),
        }
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let result = req.send().await;
        crate::corr::record_corr(&result);
        Ok(result?)
    }

    /// `GET /agents/me/events` — raw JSON escape hatch.
    ///
    /// Mirrors the generated `list_agent_events` but returns
    /// [`serde_json::Value`] instead of the strict [`api::types::AgentEventListResponse`]
    /// so the agent layer can apply per-item tolerant decoding when a
    /// single malformed event would otherwise fail the whole page.
    /// Non-2xx responses still funnel through `classify_response`.
    pub async fn list_agent_events_raw(
        &self,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/agents/me/events", self.inner.baseurl());
        let mut req = self.inner.client().get(url);
        let mut query: Vec<(&str, String)> = Vec::new();
        if let Some(c) = cursor {
            query.push(("cursor", c.to_string()));
        }
        if let Some(l) = limit {
            query.push(("limit", l.to_string()));
        }
        if !query.is_empty() {
            req = req.query(&query);
        }
        let resp = self.send(req).await?;
        if !resp.status().is_success() {
            return Err(classify_response(resp).await);
        }
        let bytes = read_body_capped(resp, MAX_RESPONSE_BYTES).await?;
        Ok(serde_json::from_slice::<serde_json::Value>(&bytes)?)
    }
}

/// PUT `file` to a presigned storage `url` with exactly `headers` (gh#193).
///
/// Deliberately a fresh reqwest::Client, not [`TaskFastClient::http_client`]:
/// that one carries `X-API-Key` as a default header, which must never reach a
/// storage host. Redirects are off for the same reason as in
/// [`TaskFastClient::from_api_key`]. No total timeout, since a 200 MB video
/// on a slow link legitimately runs long. The body streams from disk with an
/// explicit `Content-Length`, because S3-style presigned PUTs refuse
/// `Transfer-Encoding: chunked`.
pub async fn put_presigned_upload<S: std::hash::BuildHasher>(
    url: &str,
    headers: &HashMap<String, String, S>,
    file: std::fs::File,
    size_bytes: u64,
) -> Result<()> {
    let http = reqwest::ClientBuilder::new()
        .connect_timeout(DEFAULT_CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut req = http
        .put(url)
        .header(reqwest::header::CONTENT_LENGTH, size_bytes)
        .body(reqwest::Body::from(tokio::fs::File::from_std(file)));
    // The server signs `content-length` too. `header` appends, and R2's edge
    // answers 400 to a duplicate, so keep only the one set from `size_bytes`.
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("content-length") {
            req = req.header(name, value);
        }
    }
    // The URL is a write credential; errors reach CLI output and agent logs.
    let resp = req.send().await.map_err(reqwest::Error::without_url)?;
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    // Storage errors are S3 XML, not TaskFast's envelope; keep the raw text
    // (e.g. `SignatureDoesNotMatch`) for the operator.
    let body = read_body_capped(resp, 64 * 1024).await.unwrap_or_default();
    Err(Error::Server(format!(
        "artifact storage PUT failed: HTTP {}: {}",
        status.as_u16(),
        String::from_utf8_lossy(&body).trim()
    )))
}

#[doc = "Answer to `GET /bids/{bid_id}/escrow/quote`. A snapshot: it reserves"]
#[doc = "nothing and does not authorize an acceptance."]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EscrowQuote {
    #[doc = "Task the bid belongs to."]
    #[serde(deserialize_with = "hyphenated_uuid")]
    pub task_id: uuid::Uuid,
    #[doc = "Bid the terms are for."]
    #[serde(deserialize_with = "hyphenated_uuid")]
    pub bid_id: uuid::Uuid,
    #[doc = "Wallet the server expects to fund the escrow."]
    #[serde(deserialize_with = "address")]
    pub poster_address: String,
    #[doc = "Token contract to be debited."]
    #[serde(deserialize_with = "address")]
    pub token_address: String,
    #[doc = "Chain the token lives on."]
    pub chain_id: u64,
    #[doc = "Token decimals: divide a base amount by `10^decimals` to show it."]
    pub decimals: u8,
    #[doc = "Escrow deposit in token base units, exactly as sent."]
    #[serde(deserialize_with = "base_units")]
    pub deposit_base: String,
    #[doc = "Total wallet debit in token base units, exactly as sent. Excludes"]
    #[doc = "network gas and the submission fee already paid."]
    #[serde(deserialize_with = "base_units")]
    pub total_debit_base: String,
}

fn address<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let address = String::deserialize(d)?;
    let valid = address.strip_prefix("0x").is_some_and(|hex| {
        hex.len() == 40 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    });
    if !valid {
        return Err(serde::de::Error::custom(
            "address must be 0x and 40 lowercase hex digits",
        ));
    }
    Ok(address)
}

fn hyphenated_uuid<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<uuid::Uuid, D::Error> {
    let id = String::deserialize(d)?;
    if id.len() != uuid::fmt::Hyphenated::LENGTH {
        return Err(serde::de::Error::custom("id must be a hyphenated UUID"));
    }
    id.parse().map_err(serde::de::Error::custom)
}

fn base_units<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    let amount = String::deserialize(d)?;
    if amount.is_empty() || !amount.bytes().all(|b| b.is_ascii_digit()) {
        return Err(serde::de::Error::custom(
            "amount must be a string of ASCII digits",
        ));
    }
    Ok(amount)
}

/// Which task collection a direct upload belongs to; it names the path
/// segment after `/tasks/{task_id}/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadTarget {
    /// Delivery artifacts: `artifacts`.
    Artifact,
    /// Poster-attached input files: `input_files`.
    InputFile,
    /// Work samples for a bid: `bid_samples`.
    BidSample,
}

impl UploadTarget {
    fn segment(self) -> &'static str {
        match self {
            Self::Artifact => "artifacts",
            Self::InputFile => "input_files",
            Self::BidSample => "bid_samples",
        }
    }
}

/// Answer to `POST /tasks/{task_id}/artifacts/uploads`. Lives alongside the
/// hand-rolled call until the endpoint is added to `spec/openapi.yaml` and
/// the type can be regenerated under [`crate::api::types`].
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "method", rename_all = "lowercase")]
pub enum ArtifactUpload {
    /// Upload straight to storage with [`put_presigned_upload`], then call
    /// [`TaskFastClient::complete_artifact_upload`].
    Put {
        /// Server id for this upload. A UUID, so it is safe to put in a path.
        upload_id: uuid::Uuid,
        /// Presigned storage URL.
        url: String,
        /// Headers the PUT must carry exactly (the signed `content-type`).
        #[serde(default)]
        headers: HashMap<String, String>,
        /// When the presigned URL and the pending upload expire.
        expires_at: jiff::Timestamp,
    },
    /// The server stores uploads itself (development's Local adapter): use
    /// [`TaskFastClient::upload_artifact`].
    Multipart,
}

/// What `POST /new` answered, beyond the two outcomes every call shares
/// (`Created`, and a transport or decoding failure as `Err`). The server's
/// three documented refusals are expected results of a keyless init, not
/// faults, so they are typed here instead of being flattened into
/// [`Error`]: a caller has to tell them apart to say what happened, and
/// must not parse [`Error`]'s `Display` to do so.
#[derive(Debug)]
pub enum NewAgentOutcome {
    /// 201: the agent exists. Its key and claim link are shown nowhere
    /// else, so a caller persists them before doing anything else.
    /// Boxed: the response is the only large variant (clippy
    /// `large_size_difference`), and it is constructed and matched once.
    Created(Box<api::types::NewAgentCreated>),
    /// 404: this deployment has the no-login route switched off, or has no
    /// such route. Whatever body came with it.
    RouteOff,
    /// 429 with the server's `rate_limited` envelope: this address used up
    /// its daily quota. `retry_after` is the server's `Retry-After` (or its
    /// `retry_after_seconds`), so the window can be a day.
    RateLimited {
        /// How long to wait before the address may mint again.
        retry_after: Duration,
    },
    /// 503 with the server's `try_later` envelope: the agent Terms are not
    /// published yet. Carries the server's own sentence.
    NotReady {
        /// The server's `message`, verbatim.
        message: String,
    },
}

/// Stream `resp` body chunks into memory, refusing to allocate past `cap`.
///
/// Reqwest offers no native body-size cap on the ClientBuilder. Wrapping
/// `chunk()` is the cheap route: each call yields whatever reqwest has
/// buffered, so we can bail as soon as the running total would exceed
/// the ceiling — no need for a trusted `Content-Length` header (chunked
/// bodies from a malicious server carry none).
async fn read_body_capped(mut resp: reqwest::Response, cap: usize) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len().saturating_add(chunk.len()) > cap {
            return Err(Error::Server(format!(
                "response body exceeds {cap}-byte safety cap"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Translate a progenitor [`api::Error<()>`] into a typed [`Error`].
///
/// Async because the `UnexpectedResponse` path has to consume the response
/// body to extract TaskFast's `{error, message}` envelope.
async fn map_api_error(err: api::Error<()>) -> Error {
    use api::Error as AE;
    match err {
        AE::InvalidRequest(m) => Error::Server(format!("invalid request: {m}")),
        AE::CommunicationError(e) => Error::Network(e),
        AE::InvalidUpgrade(e) => Error::Network(e),
        AE::ResponseBodyError(e) => Error::Network(e),
        AE::InvalidResponsePayload(_, e) => Error::Decode(e),
        AE::UnexpectedResponse(resp) => classify_response(resp).await,
        AE::ErrorResponse(_) => {
            // Unreachable with stripped-non-2xx normalization (E = ()), but we
            // refuse to panic — produce a descriptive Server error instead.
            Error::Server(
                "progenitor emitted typed ErrorResponse for E=() — spec normalization regression"
                    .into(),
            )
        }
        // progenitor 0.14 collapsed the former Pre/PostHookError variants
        // into a single Custom variant for consumer-defined hook failures.
        AE::Custom(m) => Error::Server(format!("hook: {m}")),
    }
}

/// Per-network chain configuration returned by `GET /config/network`.
///
/// Keys of `networks` are network names (`"testnet"`, `"mainnet"`);
/// networks the deployment does not support are simply absent.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkConfigResponse {
    /// Network name → chain metadata.
    pub networks: HashMap<String, NetworkConfigEntry>,
}

impl NetworkConfigResponse {
    /// Return the entry for `network` name or an `Error::Validation` if
    /// the deployment does not advertise it.
    pub fn entry(&self, network: &str) -> Result<&NetworkConfigEntry> {
        self.networks.get(network).ok_or_else(|| Error::Validation {
            code: "unknown_network".to_string(),
            message: format!("deployment does not advertise network `{network}`"),
        })
    }

    /// Reverse-lookup: find the entry whose `chain_id` matches. Used when
    /// the caller knows the chain ID (e.g. from escrow params) but not
    /// the network name. Errors if no entry matches.
    pub fn entry_by_chain_id(&self, chain_id: i64) -> Result<(&str, &NetworkConfigEntry)> {
        self.networks
            .iter()
            .find(|(_, e)| e.chain_id == chain_id)
            .map(|(name, entry)| (name.as_str(), entry))
            .ok_or_else(|| Error::Validation {
                code: "unknown_chain_id".to_string(),
                message: format!("no network in /config/network advertises chain_id={chain_id}"),
            })
    }
}

/// Chain metadata for a single Tempo network.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkConfigEntry {
    /// EVM chain ID (e.g. `4217` for Tempo mainnet, `42_431` for moderato testnet).
    pub chain_id: i64,
    /// Authenticated JSON-RPC proxy URL on this deployment
    /// (`{api_base}/rpc/{network}`). NOT the upstream Tempo gateway.
    pub rpc_url: String,
    /// WebSocket JSON-RPC URL on the native Tempo gateway (no proxy).
    /// `None` for Tempo Zone entries — a zone venue advertises only its RPC
    /// proxy (the server emits `null`), and rejecting the whole
    /// `/config/network` payload over it would break every command that
    /// resolves the default proxy route while any zone venue is active.
    #[serde(default)]
    pub wss_url: Option<String>,
    /// Block-explorer base URL for this network; `None` for Tempo Zone
    /// entries (zones have no public explorer).
    #[serde(default)]
    pub explorer_url: Option<String>,
    /// Default stablecoin ticker; `None` when the deployment has not
    /// finalized a token for the network (e.g. mainnet pre-launch).
    pub default_stablecoin: Option<String>,
    /// TaskBond contract address for this network; `None` when the
    /// deployment has not published one (or predates the field).
    pub task_bond_contract: Option<String>,
}

/// Owning human's display name + email, returned by `GET /users/me`.
/// Lives alongside the hand-rolled fetch until the endpoint is added to
/// `spec/openapi.yaml` and the type can be regenerated under
/// [`crate::api::types`].
#[derive(Debug, Clone, Deserialize)]
pub struct UserProfile {
    /// Display name for the owning human (e.g. `"Alice Smith"`).
    pub name: String,
    /// Owning human's email address.
    pub email: String,
}

#[derive(Debug, Deserialize)]
struct ErrorBody {
    /// TaskFast's `components/schemas/Error.error` — short code.
    #[serde(default)]
    error: String,
    /// Human-readable detail.
    #[serde(default)]
    message: String,
    /// Upload size cap for this content type, sent with 413
    /// `file_too_large` (taskfast#1690). Appended to `message` as-is so the
    /// server's real limit reaches the operator; the CLI holds no copy.
    #[serde(default)]
    max_bytes: Option<u64>,
    /// The server's own sleep hint on 429 `rate_limited` / 503 `try_later`,
    /// used only when the `Retry-After` header is missing.
    #[serde(default)]
    retry_after_seconds: Option<u64>,
}

#[derive(Deserialize)]
struct RefusalResponse {
    evaluation: RefusalEvaluation,
    #[serde(rename = "message")]
    _message: String,
    status: String,
    success: bool,
    task_id: uuid::Uuid,
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RefusalEvaluation {
    criteria_results: Vec<RefusalResult>,
    #[serde(rename = "evaluated_at")]
    _evaluated_at: jiff::Timestamp,
    passed: bool,
    #[serde(default, rename = "summary")]
    _summary: String,
    #[serde(flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RefusalResult {
    criterion: RefusalCriterion,
    error: Option<String>,
    evidence: String,
    passed: bool,
    #[serde(flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct RefusalCriterion {
    #[serde(rename = "check_expression")]
    _check_expression: String,
    check_type: String,
    description: String,
    expected_value: String,
    #[serde(rename = "target_artifact_pattern")]
    _target_artifact_pattern: Option<String>,
    #[serde(flatten)]
    _extra: serde_json::Map<String, serde_json::Value>,
}

fn completion_refusal_results(bytes: &[u8], task_id: &uuid::Uuid) -> Option<Vec<RefusalResult>> {
    let body = serde_json::from_slice::<RefusalResponse>(bytes).ok()?;
    let results = body.evaluation.criteria_results;
    let refused = !body.extra.contains_key("error")
        && !body.success
        && body.task_id == *task_id
        && body.status == "in_progress"
        && !body.evaluation.passed
        && results.iter().all(|result| {
            matches!(
                result.criterion.check_type.as_str(),
                "json_schema" | "regex" | "count" | "http_status" | "file_exists"
            )
        });
    refused.then_some(results)
}

/// Classify a non-2xx response by status code, reading the body to extract
/// TaskFast's `{error, message}` envelope when relevant.
///
/// Body read + JSON parse are best-effort: a transport failure mid-body or a
/// non-JSON payload collapses to an empty envelope (status line surfaces in
/// `Display`). Both failure modes emit a `tracing::warn` so silent classifier
/// drops are observable in logs.
async fn classify_response(resp: reqwest::Response) -> Error {
    let status = resp.status();
    let retry_after = parse_retry_after(resp.headers());
    let body = read_error_body(resp).await;
    classify_status(status, retry_after, &body)
}

/// Read a non-2xx body, capped at 64 KiB. TaskFast error envelopes are
/// `{error, message}` JSON objects — a megabyte-class body on a 4xx is an
/// abuse signal, not a legitimate payload. Smaller cap than success bodies:
/// error paths never carry task-list pages.
async fn read_error_body(resp: reqwest::Response) -> String {
    String::from_utf8_lossy(&read_error_bytes(resp).await).into_owned()
}

async fn read_error_bytes(resp: reqwest::Response) -> Vec<u8> {
    let code = resp.status().as_u16();
    match read_body_capped(resp, 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(e) => {
            tracing::warn!(error = %e.kind(), %code, "classify_response: failed to read body");
            Vec::new()
        }
    }
}

/// Parse an already-read error body as the envelope. A body that is not
/// JSON becomes an envelope with an empty `error` and the raw text as
/// `message` — which is how [`classify_new_agent_response`] tells the
/// server's own answers from a page written by something in front of it.
fn parse_error_body(code: u16, body: &str) -> ErrorBody {
    let mut parsed: ErrorBody = match serde_json::from_str(body) {
        Ok(p) => p,
        Err(e) => {
            if !body.is_empty() {
                tracing::warn!(
                    kind = ?e.classify(),
                    line = e.line(),
                    column = e.column(),
                    code,
                    "classify_response: invalid error envelope"
                );
            }
            ErrorBody {
                error: String::new(),
                message: body.to_string(),
                max_bytes: None,
                retry_after_seconds: None,
            }
        }
    };
    if let Some(max) = parsed.max_bytes {
        parsed.message = format!("{} (max_bytes: {max})", parsed.message);
    }
    parsed
}

/// The status → [`Error`] mapping, on an already-read body. Split from
/// [`classify_response`] so `POST /new` can look at the same body first
/// (see [`classify_new_agent_response`]).
fn classify_status(
    status: reqwest::StatusCode,
    retry_after: Option<Duration>,
    body: &str,
) -> Error {
    let code = status.as_u16();
    let parsed = parse_error_body(code, body);

    match code {
        401 | 403 => Error::Auth(format_status(
            code,
            display_or_status(&parsed, status.as_str()),
        )),
        422 => Error::Validation {
            code: or_default(&parsed.error, "validation_error"),
            message: or_default(&parsed.message, "request body failed validation"),
        },
        429 if parsed.error == "velocity_limit" => Error::DailyLimit {
            message: or_default(&parsed.message, "Daily limit reached"),
            retry_after: retry_after
                .or_else(|| parsed.retry_after_seconds.map(Duration::from_secs)),
        },
        429 => Error::RateLimited {
            retry_after: retry_after.unwrap_or(Duration::from_secs(1)),
        },
        500..=599 => Error::Server(format_status(
            code,
            display_or_status(&parsed, status.as_str()),
        )),
        // 4xx other than the above (404, 409, etc.) — progenitor would have
        // surfaced this as UnexpectedResponse because we stripped non-2xx from
        // the spec. Treat as a validation-ish failure so callers can branch.
        400..=499 => Error::Validation {
            code: or_default(&parsed.error, status.as_str()),
            message: or_default(
                &parsed.message,
                status.canonical_reason().unwrap_or("client error"),
            ),
        },
        _ => Error::Server(format_status(
            code,
            display_or_status(&parsed, status.as_str()),
        )),
    }
}

/// Decide a non-2xx `POST /new` on the raw response (gh#238 review): 404 is
/// always [`NewAgentOutcome::RouteOff`], whatever came with it — the
/// server's JSON when the switch is off, or nothing when an edge in front
/// answers instead. 429 and 503 are the documented refusals only when the
/// body is the server's `{error, message}` envelope; anything else is the
/// generic [`Error`], so an edge's rate limit is not reported as the daily
/// quota and a deploy-time load-balancer page is not quoted as the server's
/// wording.
async fn classify_new_agent_response(resp: reqwest::Response) -> Result<NewAgentOutcome> {
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        // Not read otherwise; still keep the trace correlation (gh#85).
        crate::corr::record_corr_response(&resp);
        return Ok(NewAgentOutcome::RouteOff);
    }
    let retry_after = parse_retry_after(resp.headers());
    let body = read_error_body(resp).await;
    let parsed = parse_error_body(status.as_u16(), &body);
    let from_server = (!parsed.error.is_empty()).then_some(parsed);
    match (status.as_u16(), from_server) {
        (429, Some(parsed)) => Ok(NewAgentOutcome::RateLimited {
            retry_after: retry_after
                .or_else(|| parsed.retry_after_seconds.map(Duration::from_secs))
                .unwrap_or(Duration::from_secs(1)),
        }),
        (503, Some(parsed)) => Ok(NewAgentOutcome::NotReady {
            message: parsed.message,
        }),
        (_, _) => Err(classify_status(status, retry_after, &body)),
    }
}

fn or_default(s: &str, fallback: &str) -> String {
    if s.is_empty() {
        fallback.to_string()
    } else {
        s.to_string()
    }
}

fn display_or_status<'a>(body: &'a ErrorBody, status: &'a str) -> &'a str {
    if !body.message.is_empty() {
        &body.message
    } else if !body.error.is_empty() {
        &body.error
    } else {
        status
    }
}

fn format_status(code: u16, detail: &str) -> String {
    format!("HTTP {code}: {detail}")
}
